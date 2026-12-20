//! GitHub App auth provider.
//!
//! Mints a short-lived RS256 JWT from the configured App private
//! key, exchanges it for per-installation access tokens
//! (`POST /app/installations/{id}/access_tokens`), and resolves
//! which installation owns a repository
//! (`GET /repos/{owner}/{repo}/installation`, cached per owner).
//! An operator-pinned `installation_id` in the `github_app` block
//! short-circuits owner resolution for every repo.
//!
//! Fail-closed rules: an empty repo identity yields a credential
//! only when an installation is pinned; any mint/exchange/resolve
//! failure yields `None` (no Authorization header) rather than
//! another repo's or installation's token. Tokens are cached per
//! installation until five minutes before their GitHub-issued
//! expiry and registered as secret values on every mint. The PEM
//! is parsed into an `EncodingKey` at construction and never
//! retained or logged.

use std::collections::HashMap;
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use jsonwebtoken::{encode, Algorithm, EncodingKey, Header};
use serde::Serialize;
use url::Url;

use crate::infra::config::GitHubAppConfig;
use crate::infra::error::{register_secret_value, CaduceusError, CaduceusResult};
use crate::review::RepositoryId;

use super::auth::{AccessibleReposFuture, AuthProvider, BotLoginFuture};
use super::http_helpers::{
    read_bounded_body, same_origin, BODY_TOO_LARGE_SENTINEL, CONNECT_TIMEOUT_SECONDS,
    GITHUB_API_VERSION_VALUE, MAX_BODY_BYTES, USER_AGENT_PREFIX,
};

/// Re-mint when the cached token expires within this window.
const EXPIRY_MARGIN_SECONDS: i64 = 300;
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

/// GitHub App installation-token provider. See the module docs.
pub struct GitHubAppProvider {
    app_id: u64,
    key: EncodingKey,
    pinned_installation: Option<u64>,
    api_base: String,
    http: reqwest::Client,
    tokens: Mutex<HashMap<u64, CachedToken>>,
    installations: Mutex<HashMap<String, u64>>,
    discriminant: String,
    bot_login_cache: Mutex<Option<String>>,
}

impl GitHubAppProvider {
    /// Build a provider from the validated `github_app` block and
    /// its loaded PEM. `api_base` is the GitHub API base URL (the
    /// client's configured `api_base`); trailing slashes are
    /// trimmed. The PEM is parsed here and not retained.
    pub fn new(config: &GitHubAppConfig, pem: &str, api_base: &str) -> CaduceusResult<Self> {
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
        })
    }

    /// Resolve (minting/exchanging as needed) the installation
    /// token for `repo`. Used by the transport via
    /// [`AuthProvider::bearer_for_repo`] and by the git credential
    /// pipe (slice 3). Never returns another repo's credential.
    pub async fn token_for_repo(&self, repo: &RepositoryId) -> Option<String> {
        let installation_id = match self.installation_for(repo).await {
            Some(id) => id,
            None => return None,
        };
        self.installation_token(installation_id).await
    }

    /// Resolve a fresh installation token after the server
    /// refused `rejected` with 401 (R29/S3.1a): evict the cached
    /// token only when it is still the rejected one — a
    /// different, still-valid cached value means a concurrent
    /// caller already rotated it, and that value is returned
    /// as-is without a second exchange. Never returns
    /// `rejected`.
    pub async fn token_for_repo_after_rejection(
        &self,
        repo: &RepositoryId,
        rejected: &str,
    ) -> Option<String> {
        let installation_id = self.installation_for(repo).await?;
        {
            let mut tokens = lock(&self.tokens);
            match tokens.get(&installation_id) {
                Some(cached) if cached.token == rejected => {
                    let _evicted = tokens.remove(&installation_id);
                }
                Some(cached) if cached.expires_at_unix - unix_now() > EXPIRY_MARGIN_SECONDS => {
                    return Some(cached.token.clone());
                }
                _ => {}
            }
        }
        let fresh = self.installation_token(installation_id).await?;
        if fresh == rejected {
            return None;
        }
        Some(fresh)
    }

    /// Bot login (`<slug>[bot]`) derived from the active App
    /// credentials: JWT-authenticated `GET /app`, whose `slug`
    /// names the bot account GitHub attributes App-authored
    /// content to (S3.4a bot-hygiene identity source — never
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
            return Err(CaduceusError::Other(format!(
                "github app slug lookup rejected with status {status}"
            )));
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
    async fn installation_for(&self, repo: &RepositoryId) -> Option<u64> {
        if let Some(pinned) = self.pinned_installation {
            return Some(pinned);
        }
        if repo.owner.is_empty() || repo.repo.is_empty() {
            return None;
        }
        let cache_key = repo.owner.to_lowercase();
        {
            let installations = lock(&self.installations);
            if let Some(id) = installations.get(&cache_key) {
                return Some(*id);
            }
        }
        let id = self.fetch_installation_id(&repo.owner, &repo.repo).await?;
        lock(&self.installations).insert(cache_key, id);
        Some(id)
    }

    /// Cached token for `installation_id` while comfortably
    /// valid; otherwise mint a fresh JWT and exchange it.
    async fn installation_token(&self, installation_id: u64) -> Option<String> {
        if let Some(token) = self.cached_token(installation_id) {
            return Some(token);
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
                return None;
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
                return None;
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
            return None;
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
                return None;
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
                return None;
            }
        };
        let expires_at = body
            .get("expires_at")
            .and_then(|v| v.as_str())
            .and_then(parse_rfc3339_unix)
            .unwrap_or(0);
        register_secret_value(&token);
        lock(&self.tokens).insert(
            installation_id,
            CachedToken {
                token: token.clone(),
                expires_at_unix: expires_at,
            },
        );
        Some(token)
    }

    /// `GET /repos/{owner}/{repo}/installation` under a fresh JWT;
    /// returns the installation id from the response body.
    async fn fetch_installation_id(&self, owner: &str, repo: &str) -> Option<u64> {
        if !is_path_segment_safe(owner) || !is_path_segment_safe(repo) {
            tracing::warn!(
                event = "github_app_installation_resolve_rejected",
                app_id = self.app_id,
                owner = owner,
                repo = repo,
                "github app installation resolution rejected: unsafe owner/repo segment"
            );
            return None;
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
                return None;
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
                return None;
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
                return None;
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
                return None;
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
            return None;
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
                return None;
            }
        };
        match body.get("id").and_then(serde_json::Value::as_u64) {
            Some(id) => Some(id),
            None => {
                tracing::warn!(
                    event = "github_app_installation_resolve_rejected",
                    app_id = self.app_id,
                    owner = owner,
                    repo = repo,
                    "github app installation resolution response carried no installation id"
                );
                None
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
    /// Uses the JWT-scoped listing endpoints; `/user/repos` is a
    /// user-scoped endpoint that rejects App credentials, so it
    /// can never answer discovery under App auth.
    async fn list_accessible_repos(&self, max_pages: usize) -> CaduceusResult<Option<Vec<String>>> {
        let installation_ids = match self.pinned_installation {
            Some(id) => vec![id],
            None => self.list_installation_ids(max_pages).await?,
        };
        let mut full_names = Vec::new();
        for installation_id in installation_ids {
            full_names.extend(
                self.list_installation_repositories(installation_id, max_pages)
                    .await?,
            );
        }
        Ok(Some(full_names))
    }

    /// Every installation id this App is installed on, via
    /// `GET /app/installations` under a fresh JWT (paginated).
    async fn list_installation_ids(&self, max_pages: usize) -> CaduceusResult<Vec<u64>> {
        let mut next = Some(self.discovery_url("/app/installations")?);
        let mut ids = Vec::new();
        let mut pages = 0usize;
        while let Some(url) = next.take() {
            if pages >= max_pages {
                return Err(CaduceusError::Other(format!(
                    "github app installations listing exceeded {max_pages} pages"
                )));
            }
            pages += 1;
            let (body, following) = self.jwt_get_page(&url).await?;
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
                ids.push(id);
            }
            next = following;
        }
        Ok(ids)
    }

    /// Every non-archived, non-disabled repository full name in
    /// one installation, via
    /// `GET /app/installations/{id}/repositories` under a fresh
    /// JWT (paginated).
    async fn list_installation_repositories(
        &self,
        installation_id: u64,
        max_pages: usize,
    ) -> CaduceusResult<Vec<String>> {
        let start = format!("/app/installations/{installation_id}/repositories");
        let mut next = Some(self.discovery_url(&start)?);
        let mut full_names = Vec::new();
        let mut pages = 0usize;
        while let Some(url) = next.take() {
            if pages >= max_pages {
                return Err(CaduceusError::Other(format!(
                    "github app repositories listing for installation {installation_id} \
                     exceeded {max_pages} pages"
                )));
            }
            pages += 1;
            let (body, following) = self.jwt_get_page(&url).await?;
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

    /// Fetch one JWT-authenticated JSON page. Returns the parsed
    /// body plus the `rel="next"` URL when the server paginates.
    /// Errors name only the path and status — never the JWT.
    async fn jwt_get_page(&self, url: &Url) -> CaduceusResult<(serde_json::Value, Option<Url>)> {
        let jwt = self.mint_jwt()?;
        let response = self
            .http
            .get(url.clone())
            .bearer_auth(&jwt)
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", GITHUB_API_VERSION_VALUE)
            .send()
            .await
            .map_err(|err| {
                CaduceusError::Other(format!(
                    "github app discovery request to {} failed: {err}",
                    url.path()
                ))
            })?;
        let status = response.status().as_u16();
        let next = response
            .headers()
            .get(reqwest::header::LINK)
            .and_then(|value| value.to_str().ok())
            .and_then(crate::github::link_header::next_url_from_link_header)
            .and_then(|raw| Url::parse(&raw).ok());
        if !(200..300).contains(&status) {
            return Err(CaduceusError::Other(format!(
                "github app discovery request to {} rejected with status {status}",
                url.path()
            )));
        }
        // The next-page URL is server-supplied: never carry the
        // App JWT off-origin (same credential-scoping rule the
        // transport enforces on redirects and pagination).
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
        let body = read_bounded_json_value(response).await.map_err(|err| {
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
    ) -> Pin<Box<dyn Future<Output = Option<String>> + Send + 'a>> {
        Box::pin(async move { self.token_for_repo(repo).await })
    }

    fn bearer_after_rejection<'a>(
        &'a self,
        repo: &'a RepositoryId,
        rejected: &'a str,
    ) -> Pin<Box<dyn Future<Output = Option<String>> + Send + 'a>> {
        Box::pin(async move { self.token_for_repo_after_rejection(repo, rejected).await })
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
    let (date, time) = text.split_once('T')?;
    let mut date_parts = date.split('-');
    let year: i64 = date_parts.next()?.parse().ok()?;
    let month: u32 = date_parts.next()?.parse().ok()?;
    let day: u32 = date_parts.next()?.parse().ok()?;
    if date_parts.next().is_some() || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let (hms, offset_seconds) = match time.strip_suffix('Z') {
        Some(hms) => (hms, 0i64),
        None => {
            let (hms, offset_part) = time.split_once(['+', '-'])?;
            let sign: i64 = if time.contains('+') { 1 } else { -1 };
            let (oh, om) = offset_part.split_once(':')?;
            let offset_hours: i64 = oh.parse().ok()?;
            let offset_minutes: i64 = om.parse().ok()?;
            (hms, sign * (offset_hours * 3600 + offset_minutes * 60))
        }
    };
    let hms = hms.split('.').next()?;
    let mut hms_parts = hms.split(':');
    let hours: i64 = hms_parts.next()?.parse().ok()?;
    let minutes: i64 = hms_parts.next()?.parse().ok()?;
    let seconds: i64 = hms_parts.next()?.parse().ok()?;
    if hms_parts.next().is_some() || hours > 23 || minutes > 59 || seconds > 60 {
        return None;
    }
    // Days-from-civil (Howard Hinnant's algorithm).
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = if month > 2 { month - 3 } else { month + 9 } as i64;
    let doy = (153 * mp + 2) / 5 + day as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    Some(days * 86400 + hours * 3600 + minutes * 60 + seconds - offset_seconds)
}

#[cfg(test)]
mod tests {
    use super::parse_rfc3339_unix;

    #[test]
    fn rfc3339_zulu_parses() {
        assert_eq!(parse_rfc3339_unix("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(
            parse_rfc3339_unix("2026-12-18T16:57:00Z"),
            parse_rfc3339_unix("2026-12-18T18:57:00+02:00")
        );
        assert_eq!(
            parse_rfc3339_unix("2026-12-18T16:57:00.123Z"),
            parse_rfc3339_unix("2026-12-18T16:57:00Z")
        );
        assert_eq!(parse_rfc3339_unix("not-a-date"), None);
        assert_eq!(parse_rfc3339_unix("2026-13-01T00:00:00Z"), None);
    }
}
