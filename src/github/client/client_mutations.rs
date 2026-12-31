//! Write verbs for [`Client`]: POST, PATCH, DELETE, and label removal.

use reqwest::header::{HeaderName, AUTHORIZATION};
use url::Url;

use crate::infra::error::{CaduceusError, CaduceusResult};

use super::client_core::Client;
use super::http_helpers::{
    github_headers, header_value, map_status_with_headers, read_response_body, same_origin,
};
use super::response::Response;

#[derive(Clone, Copy)]
enum MutationVerb {
    Post,
    Patch,
    Delete,
}

impl Client {
    /// POST JSON to *url_path* under `api_base`; response
    /// verbatim. No caching (writes are not idempotent) and
    /// no redirect walk (a 201 must be the original response).
    pub async fn post(
        &self,
        url_path: &str,
        accept: &str,
        body: &[u8],
    ) -> CaduceusResult<Response> {
        let url = self.url_from_api_path(url_path)?;
        self.post_url(&url, accept, body).await
    }

    pub async fn post_url(&self, url: &Url, accept: &str, body: &[u8]) -> CaduceusResult<Response> {
        self.send_mutation(MutationVerb::Post, url, accept, Some(body))
            .await
    }

    /// PATCH JSON to *url_path*; response verbatim on 2xx or 304.
    pub async fn patch(
        &self,
        url_path: &str,
        accept: &str,
        body: &[u8],
    ) -> CaduceusResult<Response> {
        let url = self.url_from_api_path(url_path)?;
        self.patch_url(&url, accept, body).await
    }

    pub async fn patch_url(
        &self,
        url: &Url,
        accept: &str,
        body: &[u8],
    ) -> CaduceusResult<Response> {
        self.send_mutation(MutationVerb::Patch, url, accept, Some(body))
            .await
    }

    /// DELETE *url_path*; response verbatim on 2xx or 304 (204 succeeds).
    pub async fn delete(&self, url_path: &str, accept: &str) -> CaduceusResult<Response> {
        let url = self.url_from_api_path(url_path)?;
        self.delete_url(&url, accept).await
    }

    pub async fn delete_url(&self, url: &Url, accept: &str) -> CaduceusResult<Response> {
        self.send_mutation(MutationVerb::Delete, url, accept, None)
            .await
    }

    async fn send_mutation(
        &self,
        verb: MutationVerb,
        url: &Url,
        accept: &str,
        body: Option<&[u8]>,
    ) -> CaduceusResult<Response> {
        if !same_origin(&self.base_url, url) {
            return Err(CaduceusError::Other(format!(
                "refusing cross-origin mutation to {}://{} \
                 (api_base is {}://{}); credentials are never sent off-origin \
                 and no unauthenticated fallback is permitted",
                url.scheme(),
                url.host_str().unwrap_or("?"),
                self.base_url.scheme(),
                self.base_url.host_str().unwrap_or("?")
            )));
        }
        let mut headers = github_headers(accept);
        if body.is_some() {
            headers.insert(
                HeaderName::from_static("content-type"),
                header_value("application/json"),
            );
        }
        let mut sent_bearer = self.attach_bearer(&mut headers, url, None).await?;
        // Refresh-once: a 401 means the credential was refused
        // before processing, so replaying once with a fresh
        // token cannot duplicate the write. Any other outcome
        // (incl. a second 401) surfaces below — never retried.
        let mut refresh_attempted = false;
        loop {
            let mut request = match verb {
                MutationVerb::Post => self.inner.post(url.as_str()),
                MutationVerb::Patch => self.inner.patch(url.as_str()),
                MutationVerb::Delete => self.inner.delete(url.as_str()),
            };
            request = request.headers(headers.clone());
            if let Some(body) = body {
                request = request.body(body.to_vec());
            }
            let response = request.send().await?;
            let status = response.status().as_u16();
            if status == 401 && !refresh_attempted {
                if let Some(rejected) = sent_bearer.clone() {
                    if let Some(fresh) = self
                        .refreshed_bearer_after_401(url, None, &rejected)
                        .await?
                    {
                        headers.insert(AUTHORIZATION, header_value(&format!("Bearer {fresh}")));
                        sent_bearer = Some(fresh);
                        refresh_attempted = true;
                        continue;
                    }
                }
            }
            let headers_snapshot = response.headers().clone();
            let body_bytes = read_response_body(response).await?;
            if (200..300).contains(&status) || status == 304 {
                self.observe_rate_limit_headers(&headers_snapshot, status, url, None);
                return Ok(Response {
                    status,
                    final_url: url.to_string(),
                    body: body_bytes,
                    headers: headers_snapshot,
                    from_cache: false,
                });
            }
            self.observe_rate_limit_headers(&headers_snapshot, status, url, None);
            let text = String::from_utf8_lossy(&body_bytes).into_owned();
            return Err(map_status_with_headers(status, text, &headers_snapshot));
        }
    }
}
