//! Conditional GET transport for [`Client`]: ETag caching, redirect
//! walking, and the refresh-once 401 replay.

use reqwest::header::{HeaderMap, HeaderName, HeaderValue, ACCEPT, AUTHORIZATION, USER_AGENT};
use url::Url;

use crate::infra::error::{CaduceusError, CaduceusResult};

use super::cache::{cache_key, is_valid_etag, CacheEntry};
use super::client_core::Client;
use super::http_helpers::{
    header_value, join_path, map_status_with_headers, read_bounded_body, same_origin, split_query,
    BODY_TOO_LARGE_SENTINEL, GITHUB_API_VERSION_VALUE, MAX_BODY_BYTES, MAX_REDIRECTS,
    USER_AGENT_PREFIX,
};
use super::response::Response;

impl Client {
    /// Issue a conditional GET against *url_path* (joined onto
    /// ``api_base``) with the canonical GitHub headers. Stores
    /// successful bodies in the cache; on 304 reuses the last
    /// successfully parsed body verbatim.
    pub async fn get(&self, url_path: &str, accept: &str) -> CaduceusResult<Response> {
        let (path_only, query) = split_query(url_path);
        let mut url = self.base_url.clone();
        join_path(&mut url, path_only)?;
        if !query.is_empty() {
            url.set_query(Some(query));
        }
        self.get_url(&url, accept).await
    }

    /// Same as [`Client::get`] but with a fully-qualified URL. Used
    /// by callers that need to follow a Link header without
    /// rebuilding the base URL.
    pub async fn get_url(&self, url: &Url, accept: &str) -> CaduceusResult<Response> {
        self.get_url_with_identity(url, accept, None).await
    }

    /// [`Client::get_url`] with a caller-supplied repository
    /// identity hint for credential resolution. The hint is a
    /// FALLBACK ONLY: when `url`'s path parses to a repository
    /// identity, that identity always wins; the hint fills in
    /// only for paths that name their repository without an
    /// owner/repo pair — GitHub's `Link: rel="next"` pagination
    /// URLs (`/repositories/{id}/…`, CAD-152). Paginators thread
    /// the identity they already hold so page ≥2 requests carry
    /// the same credential as page 1. The hint is consumed
    /// inside the transport (after the same-origin gate) and
    /// never enters the cache key.
    pub async fn get_url_with_identity(
        &self,
        url: &Url,
        accept: &str,
        hint: Option<&crate::review::RepositoryId>,
    ) -> CaduceusResult<Response> {
        let key = cache_key(url.as_str(), accept, self.cache_auth_discriminant());
        let mut cached = self.cache.get(&key);
        let mut current = url.clone();
        let mut last_status: Option<u16> = None;
        let mut last_final_url: Option<String> = None;
        let mut last_body: Option<Vec<u8>> = None;
        let mut last_headers = reqwest::header::HeaderMap::new();
        // Refresh-retry-once state (R29/S3.1a): `override_bearer`
        // carries the re-minted credential replayed at hop 0;
        // `sent_bearer` is the token the current hop-0 attempt
        // actually sent, so the provider evicts exactly it.
        let mut hop = 0usize;
        let mut refresh_attempted = false;
        let mut override_bearer: Option<String> = None;
        let mut sent_bearer: Option<String> = None;

        while hop <= MAX_REDIRECTS {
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
            if hop == 0 {
                // Hop-0-only attach: redirect hops never re-enter
                // this block, so they carry no credential.
                if let Some(token) = &override_bearer {
                    headers.insert(AUTHORIZATION, header_value(&format!("Bearer {token}")));
                    sent_bearer = Some(token.clone());
                } else {
                    sent_bearer = self.attach_bearer(&mut headers, &current, hint).await?;
                }
            }
            if hop == 0 {
                if let Some(entry) = &cached {
                    // The ETag value contains double-quotes which
                    // are rejected by `HeaderValue::from_str`. Use
                    // the bytes-based constructor instead so the
                    // exact bytes the server returned are sent
                    // back verbatim on the next request.
                    let value = HeaderValue::from_bytes(entry.etag.as_bytes())
                        .unwrap_or_else(|_| HeaderValue::from_static(""));
                    if !value.is_empty() {
                        headers.insert(reqwest::header::IF_NONE_MATCH, value);
                    }
                }
            }
            let response = self
                .inner
                .get(current.as_str())
                .headers(headers)
                .send()
                .await?;
            let status = response.status().as_u16();
            last_status = Some(status);
            last_final_url = Some(current.to_string());

            // Refresh-retry-once (R29/S3.1a): a 401 on the
            // credentialed hop-0 request invalidates the cached
            // installation token, re-mints, and replays hop 0
            // exactly once with the fresh credential. The
            // pre-refresh conditional entry is invalidated first,
            // so the replay never sends its ETag. Hop ≥1 requests
            // carry no credential, so a 401 there is never
            // refreshed — it surfaces below like any other error.
            if status == 401 && hop == 0 && !refresh_attempted {
                if let Some(rejected) = sent_bearer.clone() {
                    if let Some(fresh) = self
                        .refreshed_bearer_after_401(&current, hint, &rejected)
                        .await
                    {
                        self.cache.invalidate(&key);
                        cached = None;
                        override_bearer = Some(fresh);
                        sent_bearer = None;
                        refresh_attempted = true;
                        continue;
                    }
                }
            }

            // Capture headers and stream body in parallel; the
            // body reader takes ownership of the response, so the
            // ETag/Location lookups must finish first.
            let headers_snapshot = response.headers().clone();
            last_headers = headers_snapshot.clone();
            let body = match read_bounded_body(response).await {
                Ok(bytes) => bytes,
                Err(CaduceusError::Other(msg)) if msg == BODY_TOO_LARGE_SENTINEL => {
                    return Err(CaduceusError::Other(format!(
                        "response body exceeds {} bytes",
                        MAX_BODY_BYTES
                    )));
                }
                Err(err) => return Err(err),
            };
            last_body = Some(body.clone());

            match status {
                200 | 201 => {
                    let etag = headers_snapshot
                        .get(reqwest::header::ETAG)
                        .and_then(|h| h.to_str().ok())
                        .map(str::to_string)
                        .unwrap_or_default();
                    if is_valid_etag(&etag) {
                        let link = headers_snapshot
                            .get(reqwest::header::LINK)
                            .and_then(|h| h.to_str().ok())
                            .map(str::to_string);
                        let entry = CacheEntry {
                            etag,
                            status,
                            body: body.clone(),
                            final_url: current.to_string(),
                            link,
                            accessed_at: 0,
                        };
                        self.cache.put(key.clone(), entry)?;
                    }
                    return Ok(Response {
                        status,
                        final_url: current.to_string(),
                        body,
                        headers: headers_snapshot,
                        from_cache: false,
                    });
                }
                304 => {
                    if let Some(entry) = cached.clone() {
                        // GitHub 304 responses omit Link; reinject the
                        // cached value so pagination callers still see
                        // rel=next after revalidation.
                        let mut headers = headers_snapshot;
                        if headers.get(reqwest::header::LINK).is_none() {
                            if let Some(link) = entry.link.as_deref() {
                                if let Ok(value) = HeaderValue::from_str(link) {
                                    headers.insert(reqwest::header::LINK, value);
                                }
                            }
                        }
                        return Ok(Response {
                            status: 304,
                            final_url: entry.final_url.clone(),
                            body: entry.body.clone(),
                            headers,
                            from_cache: true,
                        });
                    }
                    // No cached body: treat as an error. The
                    // contract says the cached body is reused on
                    // 304; absent that, there's nothing to return.
                    return Err(CaduceusError::GitHubApi {
                        status: 304,
                        message: "304 Not Modified with no cached body".to_string(),
                    });
                }
                301 | 302 | 303 | 307 | 308 => {
                    if hop == MAX_REDIRECTS {
                        return Err(CaduceusError::Other(format!(
                            "too many redirects (limit {MAX_REDIRECTS})"
                        )));
                    }
                    let location = headers_snapshot
                        .get(reqwest::header::LOCATION)
                        .and_then(|h| h.to_str().ok())
                        .ok_or_else(|| CaduceusError::GitHubApi {
                            status,
                            message: "redirect with no Location header".to_string(),
                        })?;
                    let next = current.join(location).map_err(|err| {
                        CaduceusError::Other(format!("bad redirect target {location}: {err}"))
                    })?;
                    if !same_origin(&self.base_url, &next) {
                        return Err(CaduceusError::Other(format!(
                            "cross-origin redirect refused: {} -> {}",
                            current, next
                        )));
                    }
                    current = next;
                    hop += 1;
                    continue;
                }
                _ => {
                    // 429 is rate-limit exhaustion even when the
                    // X-RateLimit-Remaining header is missing or
                    // non-zero, and secondary limits arrive as
                    // 403s. `map_status_with_headers` types both
                    // as RateLimited so the daemon's tick wrapper
                    // can record the observation via CadenceGate
                    // (#801).
                    let text = String::from_utf8_lossy(&body).into_owned();
                    return Err(map_status_with_headers(status, text, &headers_snapshot));
                }
            }
        }

        // Defensive: should be unreachable because the loop
        // returns or continues on every iteration. Surface the
        // last observation as an error if we ever get here.
        let status = last_status.unwrap_or(0);
        let final_url = last_final_url.unwrap_or_else(|| url.to_string());
        let body = last_body.unwrap_or_default();
        let text = String::from_utf8_lossy(&body).into_owned();
        let _ = final_url;
        Err(map_status_with_headers(status, text, &last_headers))
    }
}
