//! Typed GitHub API response and rate-limit observation.

use std::time::Duration;

use reqwest::header::{HeaderMap, RETRY_AFTER};

use crate::infra::error::{CaduceusError, CaduceusResult};

/// Result of a typed HTTP GET. ``final_url`` captures the URL after
/// any allowed redirects so issue verification can detect a
/// transfer (a 301/302 to a different repo is a transfer).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Response {
    pub status: u16,
    pub final_url: String,
    pub body: Vec<u8>,
    /// Raw response headers (case-insensitive). Used by the
    /// pagination loop (Link header) and by the rate-limit observer.
    pub headers: HeaderMap,
    /// True when the body was reused from the cache after a 304.
    pub from_cache: bool,
}

impl Response {
    pub fn body_text(&self) -> CaduceusResult<&str> {
        std::str::from_utf8(&self.body).map_err(|_| {
            CaduceusError::Other(format!(
                "response body is not valid UTF-8 ({} bytes)",
                self.body.len()
            ))
        })
    }

    /// Server-suggested `X-Poll-Interval` value, in seconds, if
    /// present. GitHub returns this on user-search and a few
    /// other endpoints; missing/malformed values are ignored.
    pub fn poll_interval_seconds(&self) -> Option<u64> {
        poll_interval_from_headers(&self.headers)
    }
}

/// Parsed GitHub rate-limit observation. The fields are
/// optional so the cadence / rate-limit gate can work with
/// partial headers; `remaining` is mandatory for the observer
/// to do anything useful.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RateLimitInfo {
    pub limit: Option<u32>,
    pub remaining: u32,
    pub reset_at_unix: i64,
    pub observed_at: chrono::DateTime<chrono::Utc>,
}

impl RateLimitInfo {
    /// Keep GitHub's whole-second window boundary independent of observation jitter.
    pub fn reset_at(&self, now: chrono::DateTime<chrono::Utc>) -> chrono::DateTime<chrono::Utc> {
        chrono::DateTime::from_timestamp(self.reset_at_unix, 0)
            .unwrap_or(now)
            .max(now)
    }
}

/// Parse `X-RateLimit-*` headers. Returns `None` when no
/// `X-RateLimit-Remaining` header is present. The
/// `status == 429` case is treated as exhaustion even if
/// `Remaining` is non-zero (e.g. legacy proxies that drop the
/// header on 429). The `meta` layer is responsible for the
/// `remaining == 0` policy when *not* a 429.
pub fn rate_limit_from_headers(headers: &HeaderMap, status: u16) -> Option<RateLimitInfo> {
    let remaining = headers
        .get("x-ratelimit-remaining")
        .and_then(|h| h.to_str().ok())
        .and_then(|s| s.parse::<u32>().ok())?;
    let limit = headers
        .get("x-ratelimit-limit")
        .and_then(|h| h.to_str().ok())
        .and_then(|s| s.parse::<u32>().ok());
    let reset_unix = headers
        .get("x-ratelimit-reset")
        .and_then(|h| h.to_str().ok())
        .and_then(|s| s.parse::<i64>().ok())
        .unwrap_or_else(|| chrono::Utc::now().timestamp());
    let observed_at = chrono::Utc::now();
    // 429 always counts as exhausted.
    let remaining = if status == 429 { 0 } else { remaining };
    Some(RateLimitInfo {
        limit,
        remaining,
        reset_at_unix: reset_unix,
        observed_at,
    })
}

/// Parse `X-Poll-Interval` (GitHub user-search) as seconds.
/// Malformed values return `None` so the caller can fall back to
/// the configured `poll_interval_seconds`.
pub fn poll_interval_from_headers(headers: &HeaderMap) -> Option<u64> {
    let raw = headers
        .get("x-poll-interval")
        .and_then(|h| h.to_str().ok())?
        .trim();
    raw.parse::<u64>().ok()
}

/// Parse `Retry-After` as delta-seconds or an HTTP-date.
/// Unparseable values return `None` so callers can fall back to
/// the `x-ratelimit-reset` delta.
pub fn retry_after_from_headers(headers: &HeaderMap) -> Option<Duration> {
    let text = headers
        .get(RETRY_AFTER)
        .and_then(|h| h.to_str().ok())?
        .trim();
    retry_after_from_text(text, chrono::Utc::now())
}

fn retry_after_from_text(text: &str, now: chrono::DateTime<chrono::Utc>) -> Option<Duration> {
    if let Ok(seconds) = text.parse::<u64>() {
        return Some(Duration::from_secs(seconds));
    }
    let target = chrono::DateTime::parse_from_rfc2822(text)
        .map(|dt| dt.with_timezone(&chrono::Utc))
        .ok()
        .or_else(|| {
            chrono::NaiveDateTime::parse_from_str(text, "%A, %d-%b-%y %H:%M:%S GMT")
                .or_else(|_| chrono::NaiveDateTime::parse_from_str(text, "%a %b %e %H:%M:%S %Y"))
                .ok()
                .map(|naive| naive.and_utc())
        })?;
    Some((target - now).to_std().unwrap_or(Duration::ZERO))
}
