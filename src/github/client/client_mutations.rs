//! Write verbs for [`Client`]: POST, PATCH, DELETE, label removal,
//! and the auto-merge refusal.

use reqwest::header::{HeaderMap, HeaderName, ACCEPT, AUTHORIZATION, USER_AGENT};
use url::Url;

use crate::infra::error::{CaduceusError, CaduceusResult};

use super::client_core::Client;
use super::http_helpers::{
    header_value, join_path, map_status_with_headers, read_bounded_body, split_query, ACCEPT_VALUE,
    BODY_TOO_LARGE_SENTINEL, GITHUB_API_VERSION_VALUE, MAX_BODY_BYTES, USER_AGENT_PREFIX,
};
use super::response::Response;

impl Client {
    /// POST a JSON body to *url_path* under the configured
    /// `api_base`. The response is returned verbatim — no
    /// caching (writes are not idempotent from the
    /// server's perspective) and no automatic redirect
    /// walk (a 201 must be the *original* response). The
    /// function applies the canonical `User-Agent`,
    /// `Accept`, `X-GitHub-Api-Version`, and
    /// `Authorization: Bearer …` headers; the body is sent
    /// as `application/json`.
    pub async fn post(
        &self,
        url_path: &str,
        accept: &str,
        body: &[u8],
    ) -> CaduceusResult<Response> {
        let (path_only, query) = split_query(url_path);
        let mut url = self.base_url.clone();
        join_path(&mut url, path_only)?;
        if !query.is_empty() {
            url.set_query(Some(query));
        }
        self.post_url(&url, accept, body).await
    }

    /// Same as [`Client::post`] but with a fully-qualified URL.
    /// Used when the orchestrator already has the post URL
    /// in hand (e.g. from a Link header).
    pub async fn post_url(&self, url: &Url, accept: &str, body: &[u8]) -> CaduceusResult<Response> {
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
        headers.insert(
            HeaderName::from_static("content-type"),
            header_value("application/json"),
        );
        let mut sent_bearer = self.attach_bearer(&mut headers, url, None).await?;
        // Refresh-retry-once (R29/S3.1b): a 401 means the
        // server refused the credential before processing
        // the request, so replaying this POST body exactly
        // once with a refreshed token cannot duplicate the
        // create. Every other outcome — success, 5xx,
        // transport error — is never retried (no double-send
        // exposure); a second 401 surfaces below as an
        // error, never a loop.
        let mut refresh_attempted = false;
        loop {
            let response = self
                .inner
                .post(url.as_str())
                .headers(headers.clone())
                .body(body.to_vec())
                .send()
                .await?;
            let status = response.status().as_u16();
            if status == 401 && !refresh_attempted {
                if let Some(rejected) = sent_bearer.clone() {
                    if let Some(fresh) = self.refreshed_bearer_after_401(url, None, &rejected).await
                    {
                        headers.insert(AUTHORIZATION, header_value(&format!("Bearer {fresh}")));
                        sent_bearer = Some(fresh);
                        refresh_attempted = true;
                        continue;
                    }
                }
            }
            let headers_snapshot = response.headers().clone();
            let body_bytes = match read_bounded_body(response).await {
                Ok(b) => b,
                Err(CaduceusError::Other(msg)) if msg == BODY_TOO_LARGE_SENTINEL => {
                    return Err(CaduceusError::Other(format!(
                        "response body exceeds {} bytes",
                        MAX_BODY_BYTES
                    )));
                }
                Err(err) => return Err(err),
            };
            if (200..300).contains(&status) || status == 304 {
                return Ok(Response {
                    status,
                    final_url: url.to_string(),
                    body: body_bytes,
                    headers: headers_snapshot,
                    from_cache: false,
                });
            }
            let text = String::from_utf8_lossy(&body_bytes).into_owned();
            return Err(map_status_with_headers(status, text, &headers_snapshot));
        }
    }

    /// PATCH a JSON body to *url_path* under the configured
    /// `api_base`. Follows the same pattern as [`Client::post`]
    /// but uses the HTTP PATCH method. Returns the response
    /// verbatim on 2xx or 304.
    pub async fn patch(
        &self,
        url_path: &str,
        accept: &str,
        body: &[u8],
    ) -> CaduceusResult<Response> {
        let (path_only, query) = split_query(url_path);
        let mut url = self.base_url.clone();
        join_path(&mut url, path_only)?;
        if !query.is_empty() {
            url.set_query(Some(query));
        }
        self.patch_url(&url, accept, body).await
    }

    /// Same as [`Client::patch`] but with a fully-qualified URL.
    pub async fn patch_url(
        &self,
        url: &Url,
        accept: &str,
        body: &[u8],
    ) -> CaduceusResult<Response> {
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
        headers.insert(
            HeaderName::from_static("content-type"),
            header_value("application/json"),
        );
        let mut sent_bearer = self.attach_bearer(&mut headers, url, None).await?;
        // Refresh-retry-once (R29/S3.1a): a 401 invalidates the
        // cached installation token, re-mints, and replays this
        // PATCH exactly once; a second 401 surfaces below as an
        // error — never a loop.
        let mut refresh_attempted = false;
        loop {
            let response = self
                .inner
                .patch(url.as_str())
                .headers(headers.clone())
                .body(body.to_vec())
                .send()
                .await?;
            let status = response.status().as_u16();
            if status == 401 && !refresh_attempted {
                if let Some(rejected) = sent_bearer.clone() {
                    if let Some(fresh) = self.refreshed_bearer_after_401(url, None, &rejected).await
                    {
                        headers.insert(AUTHORIZATION, header_value(&format!("Bearer {fresh}")));
                        sent_bearer = Some(fresh);
                        refresh_attempted = true;
                        continue;
                    }
                }
            }
            let headers_snapshot = response.headers().clone();
            let body_bytes = match read_bounded_body(response).await {
                Ok(b) => b,
                Err(CaduceusError::Other(msg)) if msg == BODY_TOO_LARGE_SENTINEL => {
                    return Err(CaduceusError::Other(format!(
                        "response body exceeds {} bytes",
                        MAX_BODY_BYTES
                    )));
                }
                Err(err) => return Err(err),
            };
            if (200..300).contains(&status) || status == 304 {
                return Ok(Response {
                    status,
                    final_url: url.to_string(),
                    body: body_bytes,
                    headers: headers_snapshot,
                    from_cache: false,
                });
            }
            let text = String::from_utf8_lossy(&body_bytes).into_owned();
            return Err(map_status_with_headers(status, text, &headers_snapshot));
        }
    }

    /// DELETE the resource at *url_path* under the configured
    /// `api_base`. Follows the same pattern as [`Client::post`]
    /// but uses the HTTP DELETE method. Returns the response
    /// verbatim on 2xx or 304 (204 No Content is a valid success).
    pub async fn delete(&self, url_path: &str, accept: &str) -> CaduceusResult<Response> {
        let (path_only, query) = split_query(url_path);
        let mut url = self.base_url.clone();
        join_path(&mut url, path_only)?;
        if !query.is_empty() {
            url.set_query(Some(query));
        }
        self.delete_url(&url, accept).await
    }

    /// Remove a label from an issue. Builds the encoded
    /// `DELETE /repos/{owner}/{repo}/issues/{number}/labels/{label}`
    /// path and delegates to [`Client::delete`]. Callers own the
    /// best-effort policy (204 succeeds; 404 and other failures are
    /// returned as `Err`).
    pub async fn remove_issue_label(
        &self,
        owner: &str,
        repo: &str,
        number: u64,
        label: &str,
    ) -> CaduceusResult<Response> {
        let encoded = crate::github::poll::url_encode_label(label);
        let path = format!("/repos/{owner}/{repo}/issues/{number}/labels/{encoded}");
        self.delete(&path, ACCEPT_VALUE).await
    }

    /// Same as [`Client::delete`] but with a fully-qualified URL.
    pub async fn delete_url(&self, url: &Url, accept: &str) -> CaduceusResult<Response> {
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
        let mut sent_bearer = self.attach_bearer(&mut headers, url, None).await?;
        // Refresh-retry-once (R29/S3.1a): DELETE is idempotent,
        // so a 401 invalidates the cached installation token,
        // re-mints, and replays this DELETE exactly once; a
        // second 401 surfaces below as an error — never a loop.
        let mut refresh_attempted = false;
        loop {
            let response = self
                .inner
                .delete(url.as_str())
                .headers(headers.clone())
                .send()
                .await?;
            let status = response.status().as_u16();
            if status == 401 && !refresh_attempted {
                if let Some(rejected) = sent_bearer.clone() {
                    if let Some(fresh) = self.refreshed_bearer_after_401(url, None, &rejected).await
                    {
                        headers.insert(AUTHORIZATION, header_value(&format!("Bearer {fresh}")));
                        sent_bearer = Some(fresh);
                        refresh_attempted = true;
                        continue;
                    }
                }
            }
            let headers_snapshot = response.headers().clone();
            let body_bytes = match read_bounded_body(response).await {
                Ok(b) => b,
                Err(CaduceusError::Other(msg)) if msg == BODY_TOO_LARGE_SENTINEL => {
                    return Err(CaduceusError::Other(format!(
                        "response body exceeds {} bytes",
                        MAX_BODY_BYTES
                    )));
                }
                Err(err) => return Err(err),
            };
            if (200..300).contains(&status) || status == 304 {
                return Ok(Response {
                    status,
                    final_url: url.to_string(),
                    body: body_bytes,
                    headers: headers_snapshot,
                    from_cache: false,
                });
            }
            let text = String::from_utf8_lossy(&body_bytes).into_owned();
            return Err(map_status_with_headers(status, text, &headers_snapshot));
        }
    }

    /// Refuse to enable auto-merge on a pull request. This is the
    /// runtime defence for ("Never auto-merge"). Every code
    /// path that would call the GitHub merge API must route through
    /// this method first — it always returns an error.
    ///
    /// The returned error carries the contract message from
    /// (see `src/state/checkpoints.rs`).
    pub fn enable_auto_merge(&self) -> CaduceusResult<()> {
        crate::runtime::audit::refuse_auto_merge()
    }
}
