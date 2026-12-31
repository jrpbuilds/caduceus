//! Typed GitHub API HTTP client and request methods.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use reqwest::redirect::Policy;
use url::Url;

use crate::infra::config::Config;
use crate::infra::error::{CaduceusError, CaduceusResult};

use super::auth::{AuthProvider, ANON_CACHE_DISCRIMINANT};
use super::cache::{inert_cache, HttpCache};
use super::client_identity::auth_from_config;
use super::http_helpers::{CONNECT_TIMEOUT_SECONDS, USER_AGENT_PREFIX};

pub(crate) use super::client_identity::app_provider_from_config;

#[derive(Debug)]
pub struct Client {
    pub(super) base_url: Url,
    pub(super) auth: Option<Arc<dyn AuthProvider>>,
    pub(super) timeout: Duration,
    pub(super) cache: Arc<HttpCache>,
    pub(super) inner: reqwest::Client,
    pub(super) last_rate_limit: Mutex<Option<super::response::RateLimitInfo>>,
}

impl Client {
    /// Inert client for type-only call sites; not usable for real
    /// I/O. Use [`Client::with_config`] or [`Client::with_cache`].
    pub fn new(base_url: impl Into<Arc<str>>) -> Self {
        let url_text: Arc<str> = base_url.into();
        let parsed = Url::parse(&url_text).unwrap_or_else(|_| {
            Url::parse("https://api.github.com").expect("hard-coded fallback parses")
        });
        let inner = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(CONNECT_TIMEOUT_SECONDS))
            .timeout(Duration::from_secs(60))
            .redirect(Policy::none())
            .build()
            .expect("inert reqwest client builds");
        Self {
            base_url: parsed,
            auth: None,
            timeout: Duration::from_secs(60),
            cache: Arc::new(inert_cache()),
            inner,
            last_rate_limit: Mutex::new(None),
        }
    }

    /// Client from daemon config (persistent cache loaded or
    /// created); no automatic redirects — the daemon walks them to
    /// enforce the same-host policy. A broken `github_app` block is
    /// a hard error; see `auth_from_config`.
    pub fn with_config(cfg: &Config) -> CaduceusResult<Self> {
        let base_url = Url::parse(&cfg.api_base).map_err(|err| {
            CaduceusError::Config(format!("invalid api_base {}: {err}", cfg.api_base))
        })?;
        let timeout = Duration::from_secs(cfg.http_timeout_seconds);
        let inner = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(CONNECT_TIMEOUT_SECONDS))
            .timeout(timeout)
            .redirect(Policy::none())
            .user_agent(format!("{USER_AGENT_PREFIX}/{}", env!("CARGO_PKG_VERSION")))
            .build()?;
        let cache = HttpCache::open(&cfg.state_dir)?;
        let auth = auth_from_config(cfg, &base_url)?;
        Ok(Self {
            base_url,
            auth,
            timeout,
            cache: Arc::new(cache),
            inner,
            last_rate_limit: Mutex::new(None),
        })
    }

    pub fn with_cache(cfg: &Config, cache: HttpCache) -> CaduceusResult<Self> {
        let base_url = Url::parse(&cfg.api_base).map_err(|err| {
            CaduceusError::Config(format!("invalid api_base {}: {err}", cfg.api_base))
        })?;
        let timeout = Duration::from_secs(cfg.http_timeout_seconds);
        let inner = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(CONNECT_TIMEOUT_SECONDS))
            .timeout(timeout)
            .redirect(Policy::none())
            .user_agent(format!("{USER_AGENT_PREFIX}/{}", env!("CARGO_PKG_VERSION")))
            .build()?;
        let auth = auth_from_config(cfg, &base_url)?;
        Ok(Self {
            base_url,
            auth,
            timeout,
            cache: Arc::new(cache),
            inner,
            last_rate_limit: Mutex::new(None),
        })
    }

    /// Last observed `X-RateLimit-*` snapshot from a completed request.
    pub fn last_rate_limit(&self) -> Option<super::response::RateLimitInfo> {
        self.last_rate_limit
            .lock()
            .ok()
            .and_then(|guard| guard.clone())
    }

    /// Drop the in-tick rate-limit snapshot so a later tick can
    /// observe a recovered budget. Call at tick start.
    pub fn clear_last_rate_limit(&self) {
        if let Ok(mut slot) = self.last_rate_limit.lock() {
            *slot = None;
        }
    }

    pub(super) fn observe_rate_limit_headers(
        &self,
        headers: &reqwest::header::HeaderMap,
        status: u16,
    ) {
        if let Some(info) = super::response::rate_limit_from_headers(headers, status) {
            if let Ok(mut slot) = self.last_rate_limit.lock() {
                // A later 200 with remaining > 0 must not hide an
                // earlier remaining:0 observation in the same tick.
                if slot
                    .as_ref()
                    .is_some_and(|prev| prev.remaining == 0 && info.remaining > 0)
                {
                    return;
                }
                *slot = Some(info);
            }
        }
    }

    pub fn cache(&self) -> Arc<HttpCache> {
        Arc::clone(&self.cache)
    }

    pub fn base_url(&self) -> &Url {
        &self.base_url
    }

    pub(super) fn url_from_api_path(&self, url_path: &str) -> CaduceusResult<Url> {
        let (path_only, query) = super::http_helpers::split_query(url_path);
        let mut url = self.base_url.clone();
        super::http_helpers::join_path(&mut url, path_only)?;
        if !query.is_empty() {
            url.set_query(Some(query));
        }
        Ok(url)
    }

    pub fn timeout(&self) -> Duration {
        self.timeout
    }

    /// Legacy shim for repo-agnostic callers; new code should use
    /// [`Client::token_for`] or [`Client::token_for_repo_async`].
    /// Under App auth always `None`: the sync path cannot mint or
    /// exchange, even with a pinned installation.
    pub fn token(&self) -> Option<&str> {
        self.bearer_token()
    }

    /// Sync bearer for `repo`; under App auth it cannot mint or
    /// exchange, so use [`Client::token_for_repo_async`] there.
    pub fn token_for(&self, repo: &crate::review::RepositoryId) -> Option<&str> {
        self.auth.as_ref().and_then(|a| a.bearer(repo))
    }

    pub(crate) fn app_provider(&self) -> Option<Arc<dyn AuthProvider>> {
        self.auth
            .as_ref()
            .filter(|auth| auth.is_github_app())
            .cloned()
    }

    /// Async bearer for `repo` (mints/exchanges under App auth).
    /// `None` when unavailable — never another repo's credential.
    pub async fn token_for_repo_async(&self, repo: &crate::review::RepositoryId) -> Option<String> {
        match self.auth.as_ref() {
            Some(auth) => auth.bearer_for_repo(repo).await.ok().flatten(),
            None => None,
        }
    }

    /// Repos visible to an App credential. `Ok(None)` when the
    /// credential cannot answer discovery (static/no auth; callers
    /// keep the legacy `/user/repos` path, which App credentials
    /// cannot use); `Err` when App discovery was attempted and
    /// failed.
    pub async fn github_app_accessible_repos(
        &self,
        max_pages: usize,
    ) -> CaduceusResult<Option<Vec<String>>> {
        match self.auth.as_ref() {
            Some(auth) => auth.accessible_repos(max_pages).await,
            None => Ok(None),
        }
    }

    /// Bot login (`<app-slug>[bot]`) under App auth; `Ok(None)`
    /// otherwise. Derived from active App credentials, never from
    /// wire data.
    pub async fn bot_login(&self) -> CaduceusResult<Option<String>> {
        match self.auth.as_ref() {
            Some(auth) => auth.bot_login().await,
            None => Ok(None),
        }
    }

    /// Git-transport username: `Some("token")` for PAT,
    /// `Some("x-access-token")` for App providers.
    pub fn git_username(&self) -> Option<&str> {
        self.auth.as_ref().and_then(|a| a.git_username())
    }

    /// Cache namespace, or [`ANON_CACHE_DISCRIMINANT`] when unauthenticated.
    pub fn cache_auth_discriminant(&self) -> &str {
        self.auth
            .as_ref()
            .map(|a| a.cache_discriminant())
            .unwrap_or(ANON_CACHE_DISCRIMINANT)
    }

    // Sync repo-less bearer for the legacy `Client::token` shim
    // (empty identity); `None` under App auth. Transport uses
    // `bearer_for_url`.
    fn bearer_token(&self) -> Option<&str> {
        self.auth.as_ref().and_then(|a| {
            a.bearer(&crate::review::RepositoryId {
                owner: String::new(),
                repo: String::new(),
            })
        })
    }
}
