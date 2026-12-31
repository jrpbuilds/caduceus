//! GitHub App auth provider.
//!
//! Mints a short-lived RS256 JWT from the configured App private
//! key, exchanges it for per-installation access tokens
//! (`POST /app/installations/{id}/access_tokens`), and resolves
//! which installation owns a repository
//! (`GET /repos/{owner}/{repo}/installation`, cached per owner
//! with a bounded TTL). An operator-pinned `installation_id` in
//! the `github_app` block short-circuits owner resolution for
//! every repo.
//!
//! Fail-closed rules: an empty repo identity yields a credential
//! only when an installation is pinned; mint/exchange/resolve
//! failure yields `None` (no Authorization header) rather than
//! another repo's or installation's token. Rate-limit responses
//! on provider-internal endpoints surface as
//! [`CaduceusError::RateLimited`]. Tokens are cached per
//! installation until five minutes before their GitHub-issued
//! expiry and registered as secret values on every mint. The PEM
//! is parsed into an `EncodingKey` at construction and never
//! retained or logged.

use std::collections::HashMap;
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use chrono::DateTime;
use jsonwebtoken::{encode, Algorithm, EncodingKey, Header};
use serde::Serialize;
use url::Url;

use crate::infra::config::GitHubAppConfig;
use crate::infra::error::{register_secret_value, CaduceusError, CaduceusResult};
use crate::review::RepositoryId;

use super::auth::{AccessibleReposFuture, AuthProvider, BotLoginFuture};
use super::cache::{cache_key, is_valid_etag, CacheEntry, HttpCache};
use super::http_helpers::{
    map_status_with_headers, read_bounded_body, same_origin, ACCEPT_VALUE, BODY_TOO_LARGE_SENTINEL,
    CONNECT_TIMEOUT_SECONDS, GITHUB_API_VERSION_VALUE, MAX_BODY_BYTES, USER_AGENT_PREFIX,
};
use super::rate_limit::RateLimitTracker;
use super::response::rate_limit_from_headers;

/// Re-mint when the cached token expires within this window.
const EXPIRY_MARGIN_SECONDS: i64 = 300;
/// Cache TTL when GitHub omits or garbles `expires_at`. Must
/// exceed [`EXPIRY_MARGIN_SECONDS`] so the fallback entry is
/// actually served instead of re-minting on every call.
const FALLBACK_TOKEN_TTL_SECONDS: i64 = 3000;
/// Owner→installation cache lifetime. Reinstalls recover after
/// this bound even if no exchange rejection evicted the entry.
const INSTALLATION_CACHE_TTL_SECONDS: i64 = 3600;
/// JWT backdating for clock skew between this host and GitHub.
const JWT_IAT_BACKDATE_SECONDS: i64 = 60;
/// JWT lifetime (GitHub caps `exp - iat` at 10 minutes).
const JWT_LIFETIME_SECONDS: i64 = 540;
/// Overall timeout for provider-internal HTTP calls.
const PROVIDER_HTTP_TIMEOUT_SECONDS: u64 = 30;
/// Rows per page on the discovery listings (GitHub's documented
/// maximum page size). The page budget itself is the caller's
/// configured `discovery_max_pages`, threaded through
/// [`AuthProvider::accessible_repos`] — the same budget the
/// legacy `/user/repos` discovery honors.
const DISCOVERY_PER_PAGE: u32 = 100;
/// Username git presents for App installation tokens.
const APP_GIT_USERNAME: &str = "x-access-token";

#[derive(Serialize)]
struct AppJwtClaims {
    iss: u64,
    iat: i64,
    exp: i64,
}

struct CachedToken {
    token: String,
    expires_at_unix: i64,
}

struct CachedInstallation {
    id: u64,
    cached_at_unix: i64,
}

/// GitHub App installation-token provider. See the module docs.
pub struct GitHubAppProvider {
    app_id: u64,
    key: EncodingKey,
    pinned_installation: Option<u64>,
    api_base: String,
    http: reqwest::Client,
    tokens: Mutex<HashMap<u64, CachedToken>>,
    installations: Mutex<HashMap<String, CachedInstallation>>,
    discriminant: String,
    bot_login_cache: Mutex<Option<String>>,
    cache: Arc<HttpCache>,
    rate_limits: Option<Arc<RateLimitTracker>>,
}

impl GitHubAppProvider {
    /// Build a provider from the validated `github_app` block and
    /// its loaded PEM. `api_base` is the GitHub API base URL (the
    /// client's configured `api_base`); trailing slashes are
    /// trimmed. The PEM is parsed here and not retained.
    pub fn new(config: &GitHubAppConfig, pem: &str, api_base: &str) -> CaduceusResult<Self> {
        Self::with_shared_cache(
            config,
            pem,
            api_base,
            Arc::new(HttpCache::in_memory()),
            None,
        )
    }

    /// Provider sharing `Client`'s ETag cache and rate-limit tracker.
    pub fn with_shared_cache(
        config: &GitHubAppConfig,
        pem: &str,
        api_base: &str,
        cache: Arc<HttpCache>,
        rate_limits: Option<Arc<RateLimitTracker>>,
    ) -> CaduceusResult<Self> {
        let key = EncodingKey::from_rsa_pem(pem.as_bytes()).map_err(|err| {
            CaduceusError::TokenResolution(format!(
                "github_app private key is not a valid RSA PEM: {err}"
            ))
        })?;
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(CONNECT_TIMEOUT_SECONDS))
            .timeout(Duration::from_secs(PROVIDER_HTTP_TIMEOUT_SECONDS))
            .redirect(reqwest::redirect::Policy::none())
            .user_agent(format!("{USER_AGENT_PREFIX}/{}", env!("CARGO_PKG_VERSION")))
            .build()?;
        Ok(Self {
            app_id: config.app_id,
            key,
            pinned_installation: config.installation_id,
            api_base: api_base.trim_end_matches('/').to_string(),
            http,
            tokens: Mutex::new(HashMap::new()),
            installations: Mutex::new(HashMap::new()),
            discriminant: format!("app:{}", config.app_id),
            bot_login_cache: Mutex::new(None),
            cache,
            rate_limits,
        })
    }

    fn jwt_cache_discriminant(&self) -> String {
        format!("{}:jwt", self.discriminant)
    }

    fn installation_cache_discriminant(&self, installation_id: u64) -> String {
        format!("{}:inst:{installation_id}", self.discriminant)
    }

    fn observe_discovery_rate_limit(
        &self,
        headers: &reqwest::header::HeaderMap,
        status: u16,
        installation_id: Option<u64>,
    ) {
        let Some(tracker) = self.rate_limits.as_ref() else {
            return;
        };
        let Some(info) = rate_limit_from_headers(headers, status) else {
            return;
        };
        // JWT `/app/installations` uses a separate quota. Recording
        // it under `app:<id>` would mask an exhausted installation
        // in `last_tick_observation`. JWT 403/429 already surfaces
        // as `CaduceusError::RateLimited` via `provider_rejection`.
        let Some(id) = installation_id else {
            return;
        };
        tracker.observe(&format!("inst:{id}"), info);
    }

    /// Cached installation for `owner`, ignoring TTL so rate-limit
    /// bucketing can use a still-warm map after the resolve TTL.
    fn cached_installation_id(&self, owner: &str) -> Option<u64> {
        if owner.is_empty() {
            return None;
        }
        lock(&self.installations)
            .get(&owner.to_lowercase())
            .map(|cached| cached.id)
    }

    /// Resolve (minting/exchanging as needed) the installation
    /// token for `repo`. Used by the transport via
    /// [`AuthProvider::bearer_for_repo`] and by the git credential
    /// pipe. Never returns another repo's credential.
    pub async fn token_for_repo(&self, repo: &RepositoryId) -> Option<String> {
        match self.token_for_repo_result(repo).await {
            Ok(token) => token,
            Err(err) => {
                tracing::warn!(
                    event = "github_app_token_resolution_failed",
                    app_id = self.app_id,
                    error = %err,
                    "github app token resolution failed"
                );
                None
            }
        }
    }

    async fn token_for_repo_result(&self, repo: &RepositoryId) -> CaduceusResult<Option<String>> {
        let Some(installation_id) = self.installation_for(repo).await? else {
            return Ok(None);
        };
        self.installation_token(installation_id).await
    }

    /// Resolve a fresh installation token after the server
    /// refused `rejected` with 401: evict the cached
    /// token only when it is still the rejected one — a
    /// different, still-valid cached value means a concurrent
    /// caller already rotated it, and that value is returned
    /// as-is without a second exchange. Never returns
    /// `rejected`. Also drops the owner→installation cache so a
    /// reinstall is visible without waiting out the TTL.
    #[doc(hidden)]
    pub async fn token_for_repo_after_rejection(
        &self,
        repo: &RepositoryId,
        rejected: &str,
    ) -> Option<String> {
        match self
            .token_for_repo_after_rejection_result(repo, rejected)
            .await
        {
            Ok(token) => token,
            Err(err) => {
                tracing::warn!(
                    event = "github_app_token_refresh_failed",
                    app_id = self.app_id,
                    error = %err,
                    "github app token refresh failed"
                );
                None
            }
        }
    }

    async fn token_for_repo_after_rejection_result(
        &self,
        repo: &RepositoryId,
        rejected: &str,
    ) -> CaduceusResult<Option<String>> {
        if self.pinned_installation.is_none() && !repo.owner.is_empty() {
            self.evict_owner_installation(&repo.owner);
        }
        let Some(installation_id) = self.installation_for(repo).await? else {
            return Ok(None);
        };
        self.refresh_installation_token(installation_id, rejected)
            .await
    }

    async fn refresh_installation_token(
        &self,
        installation_id: u64,
        rejected: &str,
    ) -> CaduceusResult<Option<String>> {
        {
            let mut tokens = lock(&self.tokens);
            match tokens.get(&installation_id) {
                Some(cached) if cached.token == rejected => {
                    let _evicted = tokens.remove(&installation_id);
                }
                Some(cached) if cached.expires_at_unix - unix_now() > EXPIRY_MARGIN_SECONDS => {
                    return Ok(Some(cached.token.clone()));
                }
                _ => {}
            }
        }
        let Some(fresh) = self.installation_token(installation_id).await? else {
            return Ok(None);
        };
        if fresh == rejected {
            return Ok(None);
        }
        Ok(Some(fresh))
    }

    /// Bot login (`<slug>[bot]`) derived from the active App
    /// credentials: JWT-authenticated `GET /app`, whose `slug`
    /// names the bot account GitHub attributes App-authored
    /// content to (bot-hygiene identity source — never
    /// derived from comment text). Cached for the provider's
    /// lifetime. Failures are `Err`, never a guessed login:
    /// callers under App identity fail closed rather than
    /// adopting unfiltered.
    async fn bot_login_inner(&self) -> CaduceusResult<Option<String>> {
        if let Some(cached) = lock(&self.bot_login_cache).clone() {
            return Ok(Some(cached));
        }
        let jwt = self.mint_jwt()?;
        let url = format!("{}/app", self.api_base);
        let response = self
            .http
            .get(&url)
            .bearer_auth(&jwt)
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", GITHUB_API_VERSION_VALUE)
            .send()
            .await
            .map_err(|err| CaduceusError::Other(format!("github app slug lookup failed: {err}")))?;
        let status = response.status().as_u16();
        if !(200..300).contains(&status) {
            return Err(provider_rejection(
                response,
                CaduceusError::Other(format!(
                    "github app slug lookup rejected with status {status}"
                )),
            )
            .await);
        }
        let value = read_bounded_json_value(response).await?;
        let slug = value
            .get("slug")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                CaduceusError::Other("github app slug lookup: response missing slug".to_string())
            })?;
        let login = format!("{slug}[bot]");
        *lock(&self.bot_login_cache) = Some(login.clone());
        Ok(Some(login))
    }

    /// The pinned installation, or the installation resolved for
    /// the repo's owner (cached per owner). Empty-owner repos
    /// resolve only through the pin.
    async fn installation_for(&self, repo: &RepositoryId) -> CaduceusResult<Option<u64>> {
        if let Some(pinned) = self.pinned_installation {
            return Ok(Some(pinned));
        }
        if repo.owner.is_empty() || repo.repo.is_empty() {
            return Ok(None);
        }
        let cache_key = repo.owner.to_lowercase();
        {
            let mut installations = lock(&self.installations);
            if let Some(cached) = installations.get(&cache_key) {
                if unix_now() - cached.cached_at_unix < INSTALLATION_CACHE_TTL_SECONDS {
                    return Ok(Some(cached.id));
                }
                installations.remove(&cache_key);
            }
        }
        let Some(id) = self.fetch_installation_id(&repo.owner, &repo.repo).await? else {
            return Ok(None);
        };
        lock(&self.installations).insert(
            cache_key,
            CachedInstallation {
                id,
                cached_at_unix: unix_now(),
            },
        );
        Ok(Some(id))
    }

    fn evict_owner_installation(&self, owner: &str) {
        let cache_key = owner.to_lowercase();
        let removed = lock(&self.installations).remove(&cache_key);
        if let Some(cached) = removed {
            lock(&self.tokens).remove(&cached.id);
        }
    }

    fn evict_installation_id(&self, installation_id: u64) {
        lock(&self.installations).retain(|_, cached| cached.id != installation_id);
        lock(&self.tokens).remove(&installation_id);
    }

    /// Cached token for `installation_id` while comfortably
    /// valid; otherwise mint a fresh JWT and exchange it.
    async fn installation_token(&self, installation_id: u64) -> CaduceusResult<Option<String>> {
        if let Some(token) = self.cached_token(installation_id) {
            return Ok(Some(token));
        }
        let jwt = match self.mint_jwt() {
            Ok(jwt) => jwt,
            Err(err) => {
                tracing::warn!(
                    event = "github_app_jwt_failed",
                    app_id = self.app_id,
                    error = %err,
                    "github app JWT mint failed"
                );
                return Ok(None);
            }
        };
        let url = format!(
            "{}/app/installations/{installation_id}/access_tokens",
            self.api_base
        );
        let response = match self
            .http
            .post(&url)
            .bearer_auth(&jwt)
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", GITHUB_API_VERSION_VALUE)
            .send()
            .await
        {
            Ok(r) => r,
            Err(err) => {
                tracing::warn!(
                    event = "github_app_exchange_failed",
                    app_id = self.app_id,
                    installation_id = installation_id,
                    error = %err,
                    "github app installation token exchange failed"
                );
                return Ok(None);
            }
        };
        let status = response.status().as_u16();
        if !(200..300).contains(&status) {
            tracing::warn!(
                event = "github_app_exchange_rejected",
                app_id = self.app_id,
                installation_id = installation_id,
                status = status,
                "github app installation token exchange rejected"
            );
            let err = provider_rejection(
                response,
                CaduceusError::Other(format!(
                    "github app installation token exchange rejected with status {status}"
                )),
            )
            .await;
            if matches!(err, CaduceusError::RateLimited { .. }) {
                return Err(err);
            }
            if matches!(status, 401 | 403 | 404) {
                self.evict_installation_id(installation_id);
            }
            return Ok(None);
        }
        let body: serde_json::Value = match read_bounded_json_value(response).await {
            Ok(body) => body,
            Err(err) => {
                tracing::warn!(
                    event = "github_app_exchange_failed",
                    app_id = self.app_id,
                    installation_id = installation_id,
                    status = status,
                    error = %err,
                    "github app installation token exchange response unreadable"
                );
                return Ok(None);
            }
        };
        let token = match body.get("token").and_then(|v| v.as_str()) {
            Some(token) => token.to_string(),
            None => {
                tracing::warn!(
                    event = "github_app_exchange_rejected",
                    app_id = self.app_id,
                    installation_id = installation_id,
                    "github app installation token exchange response carried no token"
                );
                return Ok(None);
            }
        };
        let expires_at = cache_expiry_unix(body.get("expires_at").and_then(|v| v.as_str()));
        register_secret_value(&token);
        lock(&self.tokens).insert(
            installation_id,
            CachedToken {
                token: token.clone(),
                expires_at_unix: expires_at,
            },
        );
        Ok(Some(token))
    }

    /// `GET /repos/{owner}/{repo}/installation` under a fresh JWT;
    /// returns the installation id from the response body.
    async fn fetch_installation_id(&self, owner: &str, repo: &str) -> CaduceusResult<Option<u64>> {
        if !is_path_segment_safe(owner) || !is_path_segment_safe(repo) {
            tracing::warn!(
                event = "github_app_installation_resolve_rejected",
                app_id = self.app_id,
                owner = owner,
                repo = repo,
                "github app installation resolution rejected: unsafe owner/repo segment"
            );
            return Ok(None);
        }
        let jwt = match self.mint_jwt() {
            Ok(jwt) => jwt,
            Err(err) => {
                tracing::warn!(
                    event = "github_app_installation_resolve_failed",
                    app_id = self.app_id,
                    owner = owner,
                    repo = repo,
                    error = %err,
                    "github app installation resolution failed: JWT mint failed"
                );
                return Ok(None);
            }
        };
        let mut url = match Url::parse(&self.api_base) {
            Ok(url) => url,
            Err(err) => {
                tracing::warn!(
                    event = "github_app_installation_resolve_failed",
                    app_id = self.app_id,
                    error = %err,
                    "github app installation resolution failed: unparseable api_base"
                );
                return Ok(None);
            }
        };
        match url.path_segments_mut() {
            Ok(mut segments) => {
                segments
                    .push("repos")
                    .push(owner)
                    .push(repo)
                    .push("installation");
            }
            Err(()) => {
                tracing::warn!(
                    event = "github_app_installation_resolve_failed",
                    app_id = self.app_id,
                    "github app installation resolution failed: api_base has no path"
                );
                return Ok(None);
            }
        }
        let response = match self
            .http
            .get(url)
            .bearer_auth(&jwt)
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", GITHUB_API_VERSION_VALUE)
            .send()
            .await
        {
            Ok(r) => r,
            Err(err) => {
                tracing::warn!(
                    event = "github_app_installation_resolve_failed",
                    app_id = self.app_id,
                    owner = owner,
                    repo = repo,
                    error = %err,
                    "github app installation resolution failed"
                );
                return Ok(None);
            }
        };
        let status = response.status().as_u16();
        if !(200..300).contains(&status) {
            tracing::warn!(
                event = "github_app_installation_resolve_rejected",
                app_id = self.app_id,
                owner = owner,
                repo = repo,
                status = status,
                "github app installation resolution rejected"
            );
            let err = provider_rejection(
                response,
                CaduceusError::Other(format!(
                    "github app installation resolution rejected with status {status}"
                )),
            )
            .await;
            if matches!(err, CaduceusError::RateLimited { .. }) {
                return Err(err);
            }
            return Ok(None);
        }
        let body: serde_json::Value = match read_bounded_json_value(response).await {
            Ok(body) => body,
            Err(err) => {
                tracing::warn!(
                    event = "github_app_installation_resolve_failed",
                    app_id = self.app_id,
                    owner = owner,
                    repo = repo,
                    status = status,
                    error = %err,
                    "github app installation resolution response unreadable"
                );
                return Ok(None);
            }
        };
        match body.get("id").and_then(serde_json::Value::as_u64) {
            Some(id) => Ok(Some(id)),
            None => {
                tracing::warn!(
                    event = "github_app_installation_resolve_rejected",
                    app_id = self.app_id,
                    owner = owner,
                    repo = repo,
                    "github app installation resolution response carried no installation id"
                );
                Ok(None)
            }
        }
    }

    fn mint_jwt(&self) -> CaduceusResult<String> {
        let now = unix_now();
        let claims = AppJwtClaims {
            iss: self.app_id,
            iat: now - JWT_IAT_BACKDATE_SECONDS,
            exp: now + JWT_LIFETIME_SECONDS,
        };
        encode(&Header::new(Algorithm::RS256), &claims, &self.key).map_err(|err| {
            CaduceusError::TokenResolution(format!("github_app JWT signing failed: {err}"))
        })
    }

    /// App-native repo discovery: every non-archived (and not
    /// disabled) repository visible to this App's installations —
    /// or only the pinned installation's when one is configured.
    async fn list_accessible_repos(&self, max_pages: usize) -> CaduceusResult<Option<Vec<String>>> {
        let mut remaining = max_pages;
        let installation_ids = match self.pinned_installation {
            Some(id) => vec![id],
            None => {
                self.list_installation_ids(&mut remaining, max_pages)
                    .await?
            }
        };
        let mut full_names = Vec::new();
        for installation_id in installation_ids {
            full_names.extend(
                self.list_installation_repositories(installation_id, &mut remaining, max_pages)
                    .await?,
            );
        }
        Ok(Some(full_names))
    }

    /// Every installation id this App is installed on, via
    /// `GET /app/installations` under a fresh JWT (paginated).
    async fn list_installation_ids(
        &self,
        remaining: &mut usize,
        max_pages: usize,
    ) -> CaduceusResult<Vec<u64>> {
        let mut next = Some(self.discovery_url("/app/installations")?);
        let mut ids = Vec::new();
        let mut visited = std::collections::HashSet::new();
        while let Some(url) = next.take() {
            crate::github::link_header::remember_page_url(
                &mut visited,
                &url,
                "github app installations listing",
            )?;
            if *remaining == 0 {
                return Err(CaduceusError::Other(format!(
                    "github app installations listing exceeded {max_pages} pages"
                )));
            }
            *remaining -= 1;
            let (body, following) = self.discovery_page(&url, None).await?;
            let installations = body.as_array().ok_or_else(|| {
                CaduceusError::Other(
                    "github app installations listing malformed: expected an array".to_string(),
                )
            })?;
            for installation in installations {
                let id = installation
                    .get("id")
                    .and_then(serde_json::Value::as_u64)
                    .ok_or_else(|| {
                        CaduceusError::Other(
                            "github app installations listing malformed: missing numeric id"
                                .to_string(),
                        )
                    })?;
                if let Some(owner) = installation
                    .pointer("/account/login")
                    .and_then(serde_json::Value::as_str)
                    .filter(|owner| !owner.is_empty())
                {
                    lock(&self.installations).insert(
                        owner.to_lowercase(),
                        CachedInstallation {
                            id,
                            cached_at_unix: unix_now(),
                        },
                    );
                }
                ids.push(id);
            }
            next = following;
        }
        Ok(ids)
    }

    async fn list_installation_repositories(
        &self,
        installation_id: u64,
        remaining: &mut usize,
        max_pages: usize,
    ) -> CaduceusResult<Vec<String>> {
        let mut next = Some(self.discovery_url("/installation/repositories")?);
        let mut full_names = Vec::new();
        let mut visited = std::collections::HashSet::new();
        while let Some(url) = next.take() {
            crate::github::link_header::remember_page_url(
                &mut visited,
                &url,
                &format!("github app repositories listing for installation {installation_id}"),
            )?;
            if *remaining == 0 {
                return Err(CaduceusError::Other(format!(
                    "github app repositories listing for installation {installation_id} \
                     exceeded {max_pages} pages"
                )));
            }
            *remaining -= 1;
            let (body, following) = self.discovery_page(&url, Some(installation_id)).await?;
            let repositories = body
                .get("repositories")
                .and_then(serde_json::Value::as_array)
                .ok_or_else(|| {
                    CaduceusError::Other(format!(
                        "github app repositories listing for installation \
                         {installation_id} malformed: missing repositories array"
                    ))
                })?;
            for repository in repositories {
                let full_name = repository
                    .get("full_name")
                    .and_then(serde_json::Value::as_str)
                    .ok_or_else(|| {
                        CaduceusError::Other(format!(
                            "github app repositories listing for installation \
                             {installation_id} malformed: missing full_name"
                        ))
                    })?;
                let archived = repository
                    .get("archived")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(false);
                let disabled = repository
                    .get("disabled")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(false);
                if !archived && !disabled {
                    full_names.push(full_name.to_string());
                }
            }
            next = following;
        }
        Ok(full_names)
    }

    /// Discovery start URL for `path` under the configured API
    /// base, with the maximum documented page size.
    fn discovery_url(&self, path: &str) -> CaduceusResult<Url> {
        Url::parse(&format!(
            "{}{path}?per_page={DISCOVERY_PER_PAGE}",
            self.api_base
        ))
        .map_err(|err| {
            CaduceusError::Other(format!(
                "github app discovery URL for {path} unparseable: {err}"
            ))
        })
    }

    async fn bearer_get(
        &self,
        url: &Url,
        token: &str,
        etag: Option<&str>,
    ) -> CaduceusResult<reqwest::Response> {
        let mut request = self
            .http
            .get(url.clone())
            .bearer_auth(token)
            .header("Accept", ACCEPT_VALUE)
            .header("X-GitHub-Api-Version", GITHUB_API_VERSION_VALUE);
        if let Some(etag) = etag {
            request = request.header(reqwest::header::IF_NONE_MATCH, etag);
        }
        request.send().await.map_err(|err| {
            CaduceusError::Other(format!(
                "github app discovery request to {} failed: {err}",
                url.path()
            ))
        })
    }

    async fn discovery_page(
        &self,
        url: &Url,
        installation_id: Option<u64>,
    ) -> CaduceusResult<(serde_json::Value, Option<Url>)> {
        let discriminant = match installation_id {
            Some(id) => self.installation_cache_discriminant(id),
            None => self.jwt_cache_discriminant(),
        };
        let key = cache_key(url.as_str(), ACCEPT_VALUE, &discriminant);
        let mut cached = self.cache.get(&key);
        let etag = cached.as_ref().map(|entry| entry.etag.clone());

        let response = match installation_id {
            None => {
                self.bearer_get(url, &self.mint_jwt()?, etag.as_deref())
                    .await?
            }
            Some(id) => {
                let missing_token = || {
                    CaduceusError::TokenResolution(format!(
                        "no discovery credential for installation {id}"
                    ))
                };
                let token = self
                    .installation_token(id)
                    .await?
                    .ok_or_else(missing_token)?;
                let response = self.bearer_get(url, &token, etag.as_deref()).await?;
                if response.status() == reqwest::StatusCode::UNAUTHORIZED {
                    self.cache.invalidate(&key);
                    cached = None;
                    let fresh = self
                        .refresh_installation_token(id, &token)
                        .await?
                        .ok_or_else(missing_token)?;
                    self.bearer_get(url, &fresh, None).await?
                } else {
                    response
                }
            }
        };
        let status = response.status().as_u16();
        let headers = response.headers().clone();
        self.observe_discovery_rate_limit(&headers, status, installation_id);

        let (body_bytes, link) = if status == 304 {
            let Some(entry) = cached else {
                return Err(CaduceusError::GitHubApi {
                    status: 304,
                    message: "304 Not Modified with no cached body".to_string(),
                });
            };
            // Prefer a fresh Link on the 304; GitHub usually omits
            // it, in which case the cached value keeps pagination.
            let link = headers
                .get(reqwest::header::LINK)
                .and_then(|value| value.to_str().ok())
                .map(str::to_string)
                .or(entry.link);
            (entry.body, link)
        } else if (200..300).contains(&status) {
            let link = headers
                .get(reqwest::header::LINK)
                .and_then(|value| value.to_str().ok())
                .map(str::to_string);
            let body = read_bounded_body(response).await.map_err(|err| match err {
                CaduceusError::Other(message) if message == BODY_TOO_LARGE_SENTINEL => {
                    CaduceusError::Other(format!(
                        "github app discovery response from {} exceeds {MAX_BODY_BYTES} bytes",
                        url.path()
                    ))
                }
                other => other,
            })?;
            let etag = headers
                .get(reqwest::header::ETAG)
                .and_then(|h| h.to_str().ok())
                .unwrap_or_default()
                .to_string();
            if is_valid_etag(&etag) {
                self.cache.put(
                    key,
                    CacheEntry {
                        etag,
                        status,
                        body: body.clone(),
                        final_url: url.to_string(),
                        link: link.clone(),
                        accessed_at: 0,
                    },
                )?;
            }
            (body, link)
        } else {
            return Err(provider_rejection(
                response,
                CaduceusError::Other(format!(
                    "github app discovery request to {} rejected with status {status}",
                    url.path()
                )),
            )
            .await);
        };

        let next = match link
            .as_deref()
            .and_then(crate::github::link_header::next_url_from_link_header)
        {
            Some(raw) => Some(Url::parse(&raw).map_err(|err| {
                CaduceusError::Other(format!(
                    "github app discovery pagination Link rel=next URL is unparseable: {err}"
                ))
            })?),
            None => None,
        };
        // A server-supplied Link must never send either credential off-origin.
        if let Some(candidate) = &next {
            let api_base = Url::parse(&self.api_base).map_err(|err| {
                CaduceusError::Other(format!(
                    "github app discovery pagination refused: unparseable api_base: {err}"
                ))
            })?;
            if !same_origin(&api_base, candidate) {
                return Err(CaduceusError::Other(format!(
                    "github app discovery pagination refused cross-origin next URL {}://{}",
                    candidate.scheme(),
                    candidate.host_str().unwrap_or("?")
                )));
            }
        }
        let body = serde_json::from_slice(&body_bytes).map_err(|err| {
            CaduceusError::Other(format!(
                "github app discovery response from {} unreadable: {err}",
                url.path()
            ))
        })?;
        Ok((body, next))
    }

    /// A still-comfortably-valid cached token, if one is held.
    fn cached_token(&self, installation_id: u64) -> Option<String> {
        let tokens = lock(&self.tokens);
        let cached = tokens.get(&installation_id)?;
        if cached.expires_at_unix - unix_now() > EXPIRY_MARGIN_SECONDS {
            Some(cached.token.clone())
        } else {
            None
        }
    }
}

impl fmt::Debug for GitHubAppProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GitHubAppProvider")
            .field("app_id", &self.app_id)
            .field("pinned_installation", &self.pinned_installation)
            .field("discriminant", &self.discriminant)
            .finish()
    }
}

impl AuthProvider for GitHubAppProvider {
    fn is_github_app(&self) -> bool {
        true
    }

    fn bearer(&self, _repo: &RepositoryId) -> Option<&str> {
        // The sync trait method returns a borrowed `&str`, which
        // cannot outlive the token-cache lock guard, and minting
        // requires async HTTP. The transport therefore always
        // uses `bearer_for_repo`; this stays `None`.
        None
    }

    fn bearer_for_repo<'a>(
        &'a self,
        repo: &'a RepositoryId,
    ) -> Pin<Box<dyn Future<Output = CaduceusResult<Option<String>>> + Send + 'a>> {
        Box::pin(async move { self.token_for_repo_result(repo).await })
    }

    fn bearer_after_rejection<'a>(
        &'a self,
        repo: &'a RepositoryId,
        rejected: &'a str,
    ) -> Pin<Box<dyn Future<Output = CaduceusResult<Option<String>>> + Send + 'a>> {
        Box::pin(async move {
            self.token_for_repo_after_rejection_result(repo, rejected)
                .await
        })
    }

    fn accessible_repos<'a>(&'a self, max_pages: usize) -> AccessibleReposFuture<'a> {
        Box::pin(async move { self.list_accessible_repos(max_pages).await })
    }

    fn bot_login<'a>(&'a self) -> BotLoginFuture<'a> {
        Box::pin(async move { self.bot_login_inner().await })
    }

    fn git_username(&self) -> Option<&str> {
        Some(APP_GIT_USERNAME)
    }

    fn cache_discriminant(&self) -> &str {
        &self.discriminant
    }

    fn rate_limit_bucket(&self, repo: &RepositoryId) -> String {
        if let Some(id) = self.pinned_installation {
            return format!("inst:{id}");
        }
        if let Some(id) = self.cached_installation_id(&repo.owner) {
            return format!("inst:{id}");
        }
        format!("app:{}", self.app_id)
    }
}

/// Whether `segment` is safe to interpolate as one API path
/// segment: non-empty, not a dot segment, and free of characters
/// that would alter the request path or inject a query/fragment.
/// (Percent-encoding of the remaining characters happens in
/// `Url::path_segments_mut`.)
fn is_path_segment_safe(segment: &str) -> bool {
    !segment.is_empty() && segment != "." && segment != ".." && !segment.contains(['/', '?', '#'])
}

/// Read a JSON response body through the shared bounded reader
/// (the same streaming cap the transport client uses) and parse
/// it. Oversize bodies map to a plain "exceeds N bytes" error —
/// never body content — so callers can log the failure without
/// leaking response material.
async fn read_bounded_json_value(response: reqwest::Response) -> CaduceusResult<serde_json::Value> {
    let bytes = read_bounded_body(response).await.map_err(|err| match err {
        CaduceusError::Other(message) if message == BODY_TOO_LARGE_SENTINEL => {
            CaduceusError::Other(format!("response body exceeds {MAX_BODY_BYTES} bytes"))
        }
        other => other,
    })?;
    serde_json::from_slice(&bytes)
        .map_err(|err| CaduceusError::Other(format!("response body unreadable: {err}")))
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Parse a GitHub RFC 3339 timestamp (`2026-12-18T16:57:00Z`, with
/// optional fractional seconds and/or a numeric offset) to unix
/// seconds. Returns `None` on malformed input.
fn parse_rfc3339_unix(text: &str) -> Option<i64> {
    DateTime::parse_from_rfc3339(text)
        .ok()
        .map(|dt| dt.timestamp())
}

/// Unix expiry to cache for an installation token. Missing or
/// unparseable `expires_at` falls back to a short TTL so a bad
/// timestamp cannot force a JWT mint + exchange on every call.
fn cache_expiry_unix(expires_at: Option<&str>) -> i64 {
    match expires_at.and_then(parse_rfc3339_unix) {
        Some(ts) => ts,
        None => {
            tracing::warn!(
                event = "github_app_expires_at_unparseable",
                expires_at = expires_at.unwrap_or(""),
                fallback_ttl_seconds = FALLBACK_TOKEN_TTL_SECONDS,
                "github app token expires_at missing or unparseable; using fallback cache TTL"
            );
            unix_now() + FALLBACK_TOKEN_TTL_SECONDS
        }
    }
}

/// Prefer a typed rate-limit error when the provider response
/// carries 429 / `Retry-After` / exhausted `x-ratelimit-*`;
/// otherwise return `fallback`.
async fn provider_rejection(response: reqwest::Response, fallback: CaduceusError) -> CaduceusError {
    let status = response.status().as_u16();
    let headers = response.headers().clone();
    let message = match read_bounded_body(response).await {
        Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
        Err(_) => String::new(),
    };
    match map_status_with_headers(status, message, &headers) {
        err @ CaduceusError::RateLimited { .. } => err,
        _ => fallback,
    }
}

#[cfg(test)]
#[path = "../../../tests/github/app_provider_unit_test.rs"]
mod tests;
