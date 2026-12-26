//! HTTP helper functions and constants used by the GitHub API client.

use reqwest::header::{HeaderMap, HeaderName, HeaderValue, ACCEPT, RETRY_AFTER, USER_AGENT};
use url::Url;

use crate::infra::error::{CaduceusError, CaduceusResult};

use super::response::retry_after_from_headers;

/// HTTP header name for the GitHub API version pin.
pub const GITHUB_API_VERSION_HEADER: &str = "X-GitHub-Api-Version";
/// Value of the API version pin per the polling contract in `src/github/poll.rs`.
pub const GITHUB_API_VERSION_VALUE: &str = "2022-11-28";
/// Accept header for the GitHub JSON API.
pub const ACCEPT_VALUE: &str = "application/vnd.github+json";
/// User-Agent prefix the daemon sends on every request.
pub const USER_AGENT_PREFIX: &str = "caduceus";
/// Maximum number of redirects allowed per request.
pub const MAX_REDIRECTS: usize = 3;
/// Connect timeout enforced on every outbound request.
pub const CONNECT_TIMEOUT_SECONDS: u64 = 10;
/// Streaming body cap before full allocation (10 MiB).
pub const MAX_BODY_BYTES: usize = 10 * 1024 * 1024;
/// Filename of the persistent HTTP cache under `state_dir/cache/`.
pub const HTTP_CACHE_FILENAME: &str = "http.json";
/// Soft ceiling on the number of conditional-cache entries. LRU
/// eviction fires when inserts would exceed this count.
pub const HTTP_CACHE_MAX_ENTRIES: usize = 512;
/// Soft ceiling on estimated on-disk JSON weight for
/// `<state_dir>/cache/http.json`. Bodies are stored as base64
/// (~1.37× raw length); `entry_weight` charges that encoded size so
/// the ceiling tracks what `ls -lh` reports and per-tick open/parse
/// stays cheap.
pub const HTTP_CACHE_MAX_BYTES: usize = 32 * 1024 * 1024;

pub(crate) const BODY_TOO_LARGE_SENTINEL: &str = "caduceus::github::body_too_large";

pub(crate) fn github_headers(accept: &str) -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(
        USER_AGENT,
        header_value(&format!(
            "{USER_AGENT_PREFIX}/{}",
            env!("CARGO_PKG_VERSION")
        )),
    );
    headers.insert(ACCEPT, header_value(accept));
    headers.insert(
        HeaderName::from_static("x-github-api-version"),
        header_value(GITHUB_API_VERSION_VALUE),
    );
    headers
}

pub(crate) async fn read_response_body(response: reqwest::Response) -> CaduceusResult<Vec<u8>> {
    match read_bounded_body(response).await {
        Ok(bytes) => Ok(bytes),
        Err(CaduceusError::Other(msg)) if msg == BODY_TOO_LARGE_SENTINEL => Err(
            CaduceusError::Other(format!("response body exceeds {MAX_BODY_BYTES} bytes")),
        ),
        Err(err) => Err(err),
    }
}

pub(crate) async fn read_bounded_body(response: reqwest::Response) -> CaduceusResult<Vec<u8>> {
    let mut buf: Vec<u8> = Vec::new();
    let mut stream = response.bytes_stream();
    use futures_util::StreamExt;
    while let Some(chunk) = stream.next().await {
        let chunk = chunk?;
        if buf.len() + chunk.len() > MAX_BODY_BYTES {
            return Err(CaduceusError::Other(BODY_TOO_LARGE_SENTINEL.to_string()));
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

pub(crate) fn map_status(status: u16, message: String) -> CaduceusError {
    // Strip any leaked credential values before the message lands in
    // a Display/Debug path. The scrub helper handles the three
    // documented credential names; the daemon's structured logger
    // and any test failure render through `Display`, so we must
    // scrub here regardless of how the variant is later rendered.
    let scrubbed = crate::infra::error::scrub(&message);
    match status {
        401 | 403 | 404 | 500 => CaduceusError::GitHubApi {
            status,
            message: scrubbed,
        },
        429 => {
            // Rate-limited responses carry headers; the caller is
            // expected to observe them via RateLimitObserver. We
            // surface the message as a regular GitHubApi error so
            // the daemon's tick wrapper can map it; rate-limit
            // parsing is owned by the meta layer.
            CaduceusError::GitHubApi {
                status,
                message: scrubbed,
            }
        }
        _ => CaduceusError::GitHubApi {
            status,
            message: scrubbed,
        },
    }
}

/// Map an error status using the response headers, typing
/// rate limits the API client can prove: primary exhaustion
/// (429, or a 403 carrying `x-ratelimit-remaining: 0`) and
/// secondary limits GitHub reports as 403 with a
/// `Retry-After` header or a secondary/abuse-detection
/// message. Typed [`CaduceusError::RateLimited`] values carry
/// numbers only — the response body is matched on (after the
/// same scrub `map_status` applies) but never stored — so the
/// daemon's tick treats rate limits as the non-fatal,
/// cadence-paced outcome they are instead of a `GitHubApi`
/// 403 that burns the loop's error budget.
pub(crate) fn map_status_with_headers(
    status: u16,
    message: String,
    headers: &HeaderMap,
) -> CaduceusError {
    if status == 429
        || is_secondary_rate_limit(status, &message, headers)
        || is_primary_rate_limit_exhausted(status, headers)
    {
        return CaduceusError::RateLimited {
            reset_at: rate_limit_reset_at(headers),
            remaining: 0,
            limit: headers
                .get("x-ratelimit-limit")
                .and_then(|h| h.to_str().ok())
                .and_then(|s| s.parse::<u32>().ok()),
        };
    }
    map_status(status, message)
}

/// Whether a 403 is a GitHub secondary rate limit: a
/// `Retry-After` header is present, or the (scrubbed) message
/// names the secondary/abuse-detection mechanism. Matching
/// runs on a lowercased copy; the body never leaves through
/// the typed error.
fn is_secondary_rate_limit(status: u16, message: &str, headers: &HeaderMap) -> bool {
    if status != 403 {
        return false;
    }
    if headers.contains_key(RETRY_AFTER) {
        return true;
    }
    let lowered = crate::infra::error::scrub(message).to_ascii_lowercase();
    lowered.contains("secondary rate limit") || lowered.contains("abuse detection")
}

/// Whether a 403 is GitHub primary rate-limit exhaustion:
/// `x-ratelimit-remaining: 0` (the REST shape when the
/// primary budget runs out; no `Retry-After`, and the body
/// names neither secondary needle). `reset_at` still
/// resolves through [`rate_limit_reset_at`] — `Retry-After`
/// when present, else the `x-ratelimit-reset` epoch delta,
/// else the 60s floor.
fn is_primary_rate_limit_exhausted(status: u16, headers: &HeaderMap) -> bool {
    status == 403
        && headers
            .get("x-ratelimit-remaining")
            .and_then(|h| h.to_str().ok())
            .is_some_and(|v| v.trim() == "0")
}

/// Seconds until the rate limit resets: `Retry-After`
/// delta-seconds when present, else the
/// `x-ratelimit-reset` epoch delta, else a 60s floor
/// matching the previous 429 handling.
fn rate_limit_reset_at(headers: &HeaderMap) -> u64 {
    if let Some(delay) = retry_after_from_headers(headers) {
        return delay.as_secs();
    }
    let now_unix = chrono::Utc::now().timestamp();
    headers
        .get("x-ratelimit-reset")
        .and_then(|h| h.to_str().ok())
        .and_then(|s| s.parse::<i64>().ok())
        .map(|reset| (reset - now_unix).max(0) as u64)
        .unwrap_or(60)
}

pub(crate) fn same_origin(base: &Url, candidate: &Url) -> bool {
    base.scheme() == candidate.scheme()
        && base.host_str() == candidate.host_str()
        && base.port_or_known_default() == candidate.port_or_known_default()
}

/// Join an API path (with optional query) onto *base* by replacing
/// the path. Distinct from [`join_path`], which appends relative
/// segments onto the existing base path.
pub(crate) fn join_api_path(base: &Url, path: &str) -> Url {
    let (path_only, query) = path.split_once('?').unwrap_or((path, ""));
    let mut url = base.clone();
    url.set_path(path_only);
    if !query.is_empty() {
        url.set_query(Some(query));
    }
    url
}

pub(crate) fn join_path(base: &mut Url, path: &str) -> CaduceusResult<()> {
    if path.starts_with('/') {
        base.set_path(path);
    } else {
        let mut combined = base.path().trim_end_matches('/').to_string();
        combined.push('/');
        combined.push_str(path.trim_start_matches('/'));
        base.set_path(&combined);
    }
    Ok(())
}

pub(crate) fn split_query(input: &str) -> (&str, &str) {
    match input.split_once('?') {
        Some((path, query)) => (path, query),
        None => (input, ""),
    }
}

pub(crate) fn header_value(value: &str) -> HeaderValue {
    // The headers we set are static (and the Accept value comes
    // from the caller-supplied Accept value, which is also
    // validated). The unwrap_or fallback is defensive only.
    HeaderValue::from_str(value)
        .unwrap_or_else(|_| HeaderValue::from_static("application/octet-stream"))
}
