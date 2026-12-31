//! Conditional GET transport for [`Client`]: ETag caching, redirect
//! walking, and the refresh-once 401 replay.

use reqwest::header::{HeaderValue, AUTHORIZATION};
use url::Url;

use crate::infra::error::{CaduceusError, CaduceusResult};

use super::cache::{cache_key, is_valid_etag, CacheEntry};
use super::client_core::Client;
use super::http_helpers::{
    github_headers, header_value, map_status_with_headers, read_response_body, same_origin,
    MAX_REDIRECTS,
};
use super::response::Response;

impl Client {
    /// Conditional GET of *url_path* joined onto `api_base`;
    /// successful bodies are cached and reused verbatim on 304.
    pub async fn get(&self, url_path: &str, accept: &str) -> CaduceusResult<Response> {
        let url = self.url_from_api_path(url_path)?;
        self.get_url(&url, accept).await
    }

    /// [`Client::get`] with a fully-qualified URL, for following
    /// a `Link` header without rebuilding the base URL.
    pub async fn get_url(&self, url: &Url, accept: &str) -> CaduceusResult<Response> {
        self.get_url_with_identity(url, accept, None).await
    }

    /// [`Client::get_url`] with a repository-identity hint for
    /// credential resolution. Fallback only: a parsed path
    /// identity always wins; the hint fills in for paths naming
    /// a repo without an owner/repo pair (numeric pagination).
    /// Consumed after the same-origin gate; never in the cache
    /// key.
    pub async fn get_url_with_identity(
        &self,
        url: &Url,
        accept: &str,
        hint: Option<&crate::review::RepositoryId>,
    ) -> CaduceusResult<Response> {
        // Hop-0 URLs, including pagination `Link` targets, must stay
        // on `api_base` under every auth mode.
        if !same_origin(&self.base_url, url) {
            return Err(CaduceusError::Other(format!(
                "refusing cross-origin request to {}://{} \
                 (api_base is {}://{}); credentials are never sent off-origin \
                 and no unauthenticated fallback is permitted",
                url.scheme(),
                url.host_str().unwrap_or("?"),
                self.base_url.scheme(),
                self.base_url.host_str().unwrap_or("?")
            )));
        }
        let key = cache_key(url.as_str(), accept, self.cache_auth_discriminant());
        let mut cached = self.cache.get(&key);
        let mut current = url.clone();
        let mut last_status: Option<u16> = None;
        let mut last_final_url: Option<String> = None;
        let mut last_body: Option<Vec<u8>> = None;
        let mut last_headers = reqwest::header::HeaderMap::new();
        // `sent_bearer` records what hop 0 sent so the provider
        // evicts exactly it on refresh.
        let mut hop = 0usize;
        let mut refresh_attempted = false;
        let mut override_bearer: Option<String> = None;
        let mut sent_bearer: Option<String> = None;

        while hop <= MAX_REDIRECTS {
            let mut headers = github_headers(accept);
            if hop == 0 {
                // Hop 0 only: redirect hops carry no credential.
                if let Some(token) = &override_bearer {
                    headers.insert(AUTHORIZATION, header_value(&format!("Bearer {token}")));
                    sent_bearer = Some(token.clone());
                } else {
                    sent_bearer = self.attach_bearer(&mut headers, &current, hint).await?;
                }
            }
            if hop == 0 {
                if let Some(entry) = &cached {
                    // `HeaderValue::from_str` rejects an ETag's
                    // quotes; build from bytes so the server's
                    // exact bytes go back verbatim.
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

            // Refresh-once: a 401 on the credentialed hop-0
            // request evicts the token, re-mints, and replays
            // hop 0 once. Invalidate the ETag entry first so the
            // replay never sends it. Hop ≥1 carries no
            // credential: its 401 surfaces below unrefreshed.
            if status == 401 && hop == 0 && !refresh_attempted {
                if let Some(rejected) = sent_bearer.clone() {
                    if let Some(fresh) = self
                        .refreshed_bearer_after_401(&current, hint, &rejected)
                        .await?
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

            // Snapshot headers before `read_bounded_body`
            // consumes the response (it takes ownership).
            let headers_snapshot = response.headers().clone();
            last_headers = headers_snapshot.clone();
            let body = read_response_body(response).await?;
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
                    self.observe_rate_limit_headers(&headers_snapshot, status, &current, hint);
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
                        // GitHub 304s omit `Link`; reinject the cached
                        // value so pagination still sees `rel=next`.
                        let mut headers = headers_snapshot;
                        if headers.get(reqwest::header::LINK).is_none() {
                            if let Some(link) = entry.link.as_deref() {
                                if let Ok(value) = HeaderValue::from_str(link) {
                                    headers.insert(reqwest::header::LINK, value);
                                }
                            }
                        }
                        self.observe_rate_limit_headers(&headers, 304, &current, hint);
                        return Ok(Response {
                            status: 304,
                            final_url: entry.final_url.clone(),
                            body: entry.body.clone(),
                            headers,
                            from_cache: true,
                        });
                    }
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
                    // 429 (even without a usable
                    // `X-RateLimit-Remaining`) and secondary-limit
                    // 403s both map to `RateLimited` so the tick
                    // wrapper can record the observation.
                    self.observe_rate_limit_headers(&headers_snapshot, status, &current, hint);
                    let text = String::from_utf8_lossy(&body).into_owned();
                    return Err(map_status_with_headers(status, text, &headers_snapshot));
                }
            }
        }

        // Unreachable by construction; surface the last
        // observation if reached.
        let status = last_status.unwrap_or(0);
        let final_url = last_final_url.unwrap_or_else(|| url.to_string());
        let body = last_body.unwrap_or_default();
        let text = String::from_utf8_lossy(&body).into_owned();
        let _ = final_url;
        Err(map_status_with_headers(status, text, &last_headers))
    }
}
