//! Persistent conditional ETag cache for the GitHub API client.
//!
//! The on-disk file is bounded by entry count and estimated JSON
//! byte weight. Mutations update an in-memory map and mark the cache
//! dirty; a single atomic rewrite happens on [`HttpCache::flush`]
//! (periodically in loop mode, at shutdown and on [`Drop`]). LRU hit stamps stay
//! in-memory only until the next mutation-triggered flush. Oversized
//! caches from older installs are trimmed on open so upgrades are
//! self-healing.

use std::collections::BTreeMap;
use std::fmt;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use serde::de::{self, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::infra::error::{CaduceusError, CaduceusResult};

use super::http_helpers::{HTTP_CACHE_FILENAME, HTTP_CACHE_MAX_BYTES, HTTP_CACHE_MAX_ENTRIES};

/// One cached response keyed by full URL + Accept header. The
/// body is stored alongside the ETag so a 304 can reuse the last
/// successfully parsed body verbatim. `link` preserves the GitHub
/// `Link` pagination header across 304 revalidation (fresh 304
/// responses omit it).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct CacheEntry {
    pub etag: String,
    pub status: u16,
    #[serde(
        serialize_with = "serialize_body_base64",
        deserialize_with = "deserialize_body_compat"
    )]
    pub body: Vec<u8>,
    pub final_url: String,
    /// Raw `Link` header from the cached 2xx response, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link: Option<String>,
    /// Monotonic access stamp for LRU eviction. Older installs omit
    /// this field; missing values default to `0` (coldest).
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub accessed_at: u64,
}

fn is_zero_u64(value: &u64) -> bool {
    *value == 0
}

fn serialize_body_base64<S>(body: &[u8], serializer: S) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    serializer.serialize_str(&BASE64.encode(body))
}

fn deserialize_body_compat<'de, D>(deserializer: D) -> Result<Vec<u8>, D::Error>
where
    D: Deserializer<'de>,
{
    struct BodyVisitor;

    impl<'de> Visitor<'de> for BodyVisitor {
        type Value = Vec<u8>;

        fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
            formatter.write_str("a base64 string or a legacy JSON byte array")
        }

        fn visit_str<E>(self, value: &str) -> Result<Self::Value, E>
        where
            E: de::Error,
        {
            BASE64
                .decode(value.as_bytes())
                .map_err(|err| E::custom(format!("invalid base64 body: {err}")))
        }

        fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
        where
            A: SeqAccess<'de>,
        {
            let mut body = Vec::with_capacity(seq.size_hint().unwrap_or(0));
            while let Some(byte) = seq.next_element::<u8>()? {
                body.push(byte);
            }
            Ok(body)
        }
    }

    deserializer.deserialize_any(BodyVisitor)
}

/// Persistent conditional cache rooted at `<state_dir>/cache/http.json`.
/// All mutations go through one mutex so concurrent detail requests
/// merge into the same locked update. Disk I/O is deferred until
/// [`HttpCache::flush`] so a tick pays one rewrite regardless of how
/// many responses it cached.
#[derive(Debug)]
pub struct HttpCache {
    path: Option<PathBuf>,
    state: Mutex<CacheState>,
    max_entries: usize,
    max_bytes: usize,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct CacheState {
    by_key: BTreeMap<String, CacheEntry>,
    /// Monotonic clock advanced on every insert/touch. Not required
    /// for correctness of conditional GETs; drives LRU only.
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    access_clock: u64,
    /// In-memory dirty flag; never written to disk.
    #[serde(skip)]
    dirty: bool,
}

impl HttpCache {
    /// Open or create the cache rooted at *state_dir* with the
    /// default entry/byte ceilings. Missing directories are created
    /// with mode `0700`; missing files yield an empty cache;
    /// malformed JSON is dropped on first read so a corruption
    /// cannot poison every tick. An oversized file from an older
    /// install is trimmed to the ceilings and rewritten immediately.
    pub fn open(state_dir: &Path) -> CaduceusResult<Self> {
        Self::open_with_limits(state_dir, HTTP_CACHE_MAX_ENTRIES, HTTP_CACHE_MAX_BYTES)
    }

    /// Like [`HttpCache::open`] but with caller-supplied ceilings
    /// (integration tests use small limits to exercise eviction).
    pub fn open_with_limits(
        state_dir: &Path,
        max_entries: usize,
        max_bytes: usize,
    ) -> CaduceusResult<Self> {
        let dir = state_dir.join("cache");
        if !dir.exists() {
            std::fs::create_dir_all(&dir)?;
            set_secure_dir_mode(&dir)?;
        }
        let path = dir.join(HTTP_CACHE_FILENAME);
        let mut state = if path.exists() {
            read_cache_file(&path)?
        } else {
            CacheState::default()
        };
        let max_entries = max_entries.max(1);
        let max_bytes = max_bytes.max(1);
        let trimmed = enforce_bounds(&mut state, max_entries, max_bytes);
        if trimmed {
            // Persist the healed bound immediately so the next tick
            // does not re-parse an unbounded legacy file. Cache I/O
            // is advisory: a transient write failure keeps the
            // in-memory trim and retries on the tick-end flush.
            match write_cache_file(&path, &state) {
                Ok(()) => state.dirty = false,
                Err(err) => {
                    tracing::warn!(
                        error = %err,
                        path = %path.display(),
                        "http cache heal write failed; continuing with trimmed in-memory state"
                    );
                    state.dirty = true;
                }
            }
        }
        Ok(Self {
            path: Some(path),
            state: Mutex::new(state),
            max_entries,
            max_bytes,
        })
    }

    /// Process-local cache with no filesystem path. `flush` and
    /// `Drop` are no-ops, so callers that must not touch disk
    /// (inert clients, direct `GitHubAppProvider::new`) stay
    /// zero-I/O.
    pub fn in_memory() -> Self {
        Self {
            path: None,
            state: Mutex::new(CacheState::default()),
            max_entries: HTTP_CACHE_MAX_ENTRIES,
            max_bytes: HTTP_CACHE_MAX_BYTES,
        }
    }

    /// Path to the cache file (test seam). `None` for an in-memory cache.
    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// Configured entry ceiling (test seam).
    pub fn max_entries(&self) -> usize {
        self.max_entries
    }

    /// Configured approximate byte ceiling (test seam).
    pub fn max_bytes(&self) -> usize {
        self.max_bytes
    }

    /// Number of entries currently held in memory (test seam).
    pub fn len(&self) -> usize {
        let guard = self.state.lock().expect("http cache lock poisoned");
        guard.by_key.len()
    }

    /// Whether the in-memory map is empty (test seam).
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Approximate cached byte weight (test seam).
    #[doc(hidden)]
    pub fn weight_bytes(&self) -> usize {
        let guard = self.state.lock().expect("http cache lock poisoned");
        total_weight(&guard)
    }

    /// Whether the in-memory map has unflushed mutations (test seam).
    #[doc(hidden)]
    pub fn is_dirty(&self) -> bool {
        let guard = self.state.lock().expect("http cache lock poisoned");
        guard.dirty
    }

    /// Build a fresh cache instance pointing at the same file.
    /// Used by [`Client::new`] to clone the inert cache without
    /// sharing the mutex across callers.
    pub fn clone_state(&self) -> Self {
        Self {
            path: self.path.clone(),
            state: Mutex::new(CacheState::default()),
            max_entries: self.max_entries,
            max_bytes: self.max_bytes,
        }
    }

    /// Borrow the cached entry for *key*. Returns `None` when there
    /// is no entry, when the entry's stored ETag is malformed, or
    /// when the stored ETag is the empty string. A hit advances the
    /// in-memory LRU stamp without marking the cache dirty — stamps
    /// persist on the next mutation-triggered flush.
    pub fn get(&self, key: &str) -> Option<CacheEntry> {
        let mut guard = self.state.lock().expect("http cache lock poisoned");
        let entry = match guard.by_key.get(key) {
            Some(entry) if is_valid_etag(&entry.etag) => entry.clone(),
            _ => return None,
        };
        touch(&mut guard, key);
        Some(entry)
    }

    /// Store *entry* under *key*. Updates the in-memory map, enforces
    /// LRU ceilings, and marks the cache dirty. Disk persistence is
    /// deferred to [`HttpCache::flush`] so per-insert cost stays
    /// independent of total cache size.
    pub fn put(&self, key: String, entry: CacheEntry) -> CaduceusResult<()> {
        let mut guard = self.state.lock().expect("http cache lock poisoned");
        if !is_valid_etag(&entry.etag) {
            // An invalid ETag is dropped, not stored — the next
            // caller can rebuild a clean entry from a fresh 200.
            if guard.by_key.remove(&key).is_some() {
                guard.dirty = true;
            }
            return Ok(());
        }
        let mut entry = entry;
        guard.access_clock = guard.access_clock.saturating_add(1);
        entry.accessed_at = guard.access_clock;
        guard.by_key.insert(key, entry);
        let _ = enforce_bounds(&mut guard, self.max_entries, self.max_bytes);
        guard.dirty = true;
        Ok(())
    }

    /// Remove the entry for *key*, if any, marking the cache
    /// dirty only when an entry was actually dropped. The
    /// 401-refresh lane invalidates the pre-refresh conditional
    /// entry so the retry never replays against it.
    pub fn invalidate(&self, key: &str) {
        let mut guard = self.state.lock().expect("http cache lock poisoned");
        if guard.by_key.remove(key).is_some() {
            guard.dirty = true;
        }
    }

    /// Write the in-memory map to disk when dirty. No-op when clean.
    /// Safe to call repeatedly; the tick path flushes once at the end.
    pub fn flush(&self) -> CaduceusResult<()> {
        let mut guard = self.state.lock().expect("http cache lock poisoned");
        flush_locked(self.path.as_deref(), &mut guard)
    }
}

impl Drop for HttpCache {
    fn drop(&mut self) {
        // Poison-tolerant best-effort flush. A panic while holding
        // the mutex must not double-panic from Drop and abort.
        let Ok(mut guard) = self.state.lock() else {
            return;
        };
        if !guard.dirty {
            return;
        }
        let Some(path) = self.path.as_deref() else {
            return;
        };
        if write_cache_file(path, &guard).is_ok() {
            guard.dirty = false;
        }
    }
}

fn flush_locked(path: Option<&Path>, state: &mut CacheState) -> CaduceusResult<()> {
    let Some(path) = path else {
        return Ok(());
    };
    if !state.dirty {
        return Ok(());
    }
    write_cache_file(path, state)?;
    state.dirty = false;
    Ok(())
}

fn touch(state: &mut CacheState, key: &str) {
    state.access_clock = state.access_clock.saturating_add(1);
    let stamp = state.access_clock;
    if let Some(entry) = state.by_key.get_mut(key) {
        entry.accessed_at = stamp;
        // Deliberately leave `dirty` alone: hit stamps stay
        // in-memory so all-304 ticks do not rewrite the file.
    }
}

/// Estimated on-disk JSON contribution for one entry under the
/// current encoding (base64 body string + JSON string fields).
fn entry_weight(key: &str, entry: &CacheEntry) -> usize {
    // Rough JSON object framing for the entry value plus the map key.
    const ENTRY_FRAMING: usize = 64;
    json_string_weight(key)
        .saturating_add(json_string_weight(&entry.etag))
        .saturating_add(base64_json_string_weight(entry.body.len()))
        .saturating_add(json_string_weight(&entry.final_url))
        .saturating_add(
            entry
                .link
                .as_ref()
                .map_or(0, |link| json_string_weight(link)),
        )
        .saturating_add(ENTRY_FRAMING)
}

fn json_string_weight(value: &str) -> usize {
    // Quotes plus content; escapes are rare in our keys/URLs/etags.
    value.len().saturating_add(2)
}

fn base64_json_string_weight(raw_len: usize) -> usize {
    // STANDARD base64 length is 4 * ceil(n / 3), plus JSON quotes.
    let encoded = raw_len
        .saturating_add(2)
        .saturating_div(3)
        .saturating_mul(4);
    encoded.saturating_add(2)
}

fn total_weight(state: &CacheState) -> usize {
    state
        .by_key
        .iter()
        .map(|(key, entry)| entry_weight(key, entry))
        .fold(0usize, usize::saturating_add)
}

/// Evict least-recently-used entries until both ceilings hold.
/// Uses a single O(n log n) pass so legacy self-heal of large files
/// does not stall the first post-upgrade tick. Returns `true` when
/// at least one entry was removed.
fn enforce_bounds(state: &mut CacheState, max_entries: usize, max_bytes: usize) -> bool {
    let len = state.by_key.len();
    if len == 0 {
        return false;
    }
    let weight = total_weight(state);
    if len <= max_entries && weight <= max_bytes {
        return false;
    }
    if len == 1 {
        // A single entry may exceed the byte ceiling (response
        // bodies are capped at MAX_BODY_BYTES). Keep it so a
        // freshly inserted hot key is not discarded immediately.
        return false;
    }

    let mut ranked: Vec<(u64, String, usize)> = state
        .by_key
        .iter()
        .map(|(key, entry)| (entry.accessed_at, key.clone(), entry_weight(key, entry)))
        .collect();
    // Hottest first; tie-break by key for determinism.
    ranked.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));

    let mut keep = BTreeMap::new();
    let mut kept_weight = 0usize;
    for (idx, (_stamp, key, entry_weight)) in ranked.into_iter().enumerate() {
        let Some(entry) = state.by_key.remove(&key) else {
            continue;
        };
        let would_exceed_entries = keep.len() >= max_entries;
        let would_exceed_bytes = kept_weight
            .checked_add(entry_weight)
            .is_none_or(|next| next > max_bytes);
        // Always keep the hottest entry even when it alone exceeds
        // the byte ceiling (mirrors the previous single-entry latch).
        if idx > 0 && (would_exceed_entries || would_exceed_bytes) {
            continue;
        }
        kept_weight = kept_weight.saturating_add(entry_weight);
        keep.insert(key, entry);
    }

    let evicted = keep.len() < len;
    state.by_key = keep;
    if evicted {
        state.dirty = true;
    }
    evicted
}

fn read_cache_file(path: &Path) -> CaduceusResult<CacheState> {
    let bytes = std::fs::read(path).map_err(|err| CaduceusError::StateCorrupt {
        path: path.to_path_buf(),
        message: format!("read http cache: {err}"),
    })?;
    if bytes.is_empty() {
        return Ok(CacheState::default());
    }
    match serde_json::from_slice::<CacheState>(&bytes) {
        Ok(state) => Ok(state),
        // Corruption recovery: drop the bad file, start over. The
        // contract says "Invalid cache JSON drops only the affected
        // cache entry and refetches unconditionally"; the only entry
        // we have is the whole file, so dropping it is the
        // narrowest safe recovery.
        Err(_) => {
            let _ = std::fs::remove_file(path);
            Ok(CacheState::default())
        }
    }
}

fn write_cache_file(path: &Path, state: &CacheState) -> CaduceusResult<()> {
    let body = serde_json::to_vec(state)
        .map_err(|err| CaduceusError::Other(format!("serialise http cache: {err}")))?;
    let parent = path.parent().ok_or_else(|| {
        CaduceusError::Other(format!("http cache path has no parent: {}", path.display()))
    })?;
    if !parent.exists() {
        std::fs::create_dir_all(parent)?;
        set_secure_dir_mode(parent)?;
    }
    let tmp = parent.join(format!(
        ".{}.{}.tmp",
        HTTP_CACHE_FILENAME,
        ulid::Ulid::generate()
    ));
    {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)?;
        file.write_all(&body)?;
        file.sync_all()?;
    }
    std::fs::rename(&tmp, path)?;
    set_secure_file_mode(path)?;
    Ok(())
}

fn set_secure_dir_mode(path: &Path) -> CaduceusResult<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let perms = std::fs::Permissions::from_mode(0o700);
        std::fs::set_permissions(path, perms)?;
    }
    Ok(())
}

fn set_secure_file_mode(path: &Path) -> CaduceusResult<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let perms = std::fs::Permissions::from_mode(0o600);
        std::fs::set_permissions(path, perms)?;
    }
    Ok(())
}

/// Validates an ETag header value per RFC 7232. The only permitted
/// shapes are the strong quoted form (`"abc"`) and the weak
/// prefixed form (`W/"abc"`); anything else is treated as a
/// cache-busting marker so the next request refetches.
pub fn is_valid_etag(value: &str) -> bool {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return false;
    }
    let after_weak = trimmed.strip_prefix("W/").unwrap_or(trimmed);
    let after_open = match after_weak.strip_prefix('"') {
        Some(s) => s,
        None => return false,
    };
    let body = match after_open.strip_suffix('"') {
        Some(s) => s,
        None => return false,
    };
    !body.is_empty() && !body.contains('\u{0}')
}

/// Build the cache key for a given URL + Accept + auth-discriminant
/// triple. URL is the full URL (after any normalisation); Accept
/// header is the relevant GitHub media type; the discriminant
/// namespaces entries per credential so bodies cached
/// under one token are never served to another.
pub fn cache_key(url: &str, accept: &str, auth_discriminant: &str) -> String {
    format!("{url}\u{0}{accept}\u{0}{auth_discriminant}")
}

/// Lazily-initialised in-memory cache used by [`Client::new`].
/// The pointer is process-wide because `Client::new` is documented
/// as inert (no real I/O); any test that actually exercises
/// caching should construct via [`Client::with_cache`].
pub(crate) fn inert_cache() -> HttpCache {
    static CACHE: OnceLock<HttpCache> = OnceLock::new();
    CACHE.get_or_init(HttpCache::in_memory).clone_state()
}
