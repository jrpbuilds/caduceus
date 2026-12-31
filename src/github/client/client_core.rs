//! Typed GitHub API HTTP client and request methods.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use reqwest::redirect::Policy;
use url::Url;

use crate::infra::config::Config;
use crate::infra::error::{CaduceusError, CaduceusResult};
use crate::review::RepositoryId;

use super::auth::{AuthProvider, ANON_CACHE_DISCRIMINANT};
use super::cache::{inert_cache, HttpCache};
use super::client_identity::{auth_from_config, repo_identity_for_url};
use super::http_helpers::{CONNECT_TIMEOUT_SECONDS, USER_AGENT_PREFIX};
use super::rate_limit::{RateLimitBudgetTier, RateLimitTracker};
use super::response::RateLimitInfo;

pub(crate) use super::client_identity::app_provider_from_config;

/// Default in-memory discovery TTL: reuse the watched-repo list
/// across ticks without repeating `/user/repos` or App listings.
pub const DISCOVERY_CACHE_TTL: Duration = Duration::from_secs(600);

#[derive(Debug, Clone)]
struct CachedDiscovery {
    repos: Vec<String>,
    max_pages: usize,
    cached_at: Instant,
}

#[derive(Debug)]
pub struct Client {
    pub(super) base_url: Url,
    pub(super) auth: Option<Arc<dyn AuthProvider>>,
    pub(super) timeout: Duration,
    pub(super) cache: Arc<HttpCache>,
    pub(super) inner: reqwest::Client,
    pub(super) rate_limits: Arc<RateLimitTracker>,
    discovery_cache: Mutex<Option<CachedDiscovery>>,
    discovery_ttl: Mutex<Duration>,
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
            rate_limits: Arc::new(RateLimitTracker::new()),
            discovery_cache: Mutex::new(None),
            discovery_ttl: Mutex::new(DISCOVERY_CACHE_TTL),
        }
    }

    /// Client from daemon config (persistent cache loaded or
    /// created); no automatic redirects — the daemon walks them to
    /// enforce the same-host policy. A broken `github_app` block is
    /// a hard error; see `auth_from_config`.
    pub fn with_config(cfg: &Config) -> CaduceusResult<Self> {
        let cache = HttpCache::open(&cfg.state_dir)?;
        Self::with_cache(cfg, cache)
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
        let cache = Arc::new(cache);
        let rate_limits = Arc::new(RateLimitTracker::new());
        let auth = auth_from_config(cfg, &base_url, Arc::clone(&cache), Arc::clone(&rate_limits))?;
        Ok(Self {
            base_url,
            auth,
            timeout,
            cache,
            inner,
            rate_limits,
            discovery_cache: Mutex::new(None),
            discovery_ttl: Mutex::new(DISCOVERY_CACHE_TTL),
        })
    }

    /// Last observed `X-RateLimit-*` snapshot from a completed request.
    pub fn last_rate_limit(&self) -> Option<RateLimitInfo> {
        self.rate_limits.last_tick_observation()
    }

    /// Drop the in-tick rate-limit snapshot so a later tick can
    /// observe a recovered budget. Call at tick start.
    pub fn clear_last_rate_limit(&self) {
        self.rate_limits.clear_tick();
    }

    pub(super) fn observe_rate_limit_headers(
        &self,
        headers: &reqwest::header::HeaderMap,
        status: u16,
        url: &Url,
        hint: Option<&RepositoryId>,
    ) {
        if let Some(info) = super::response::rate_limit_from_headers(headers, status) {
            let repo = repo_identity_for_url(url, hint);
            let bucket = self.rate_limit_bucket(&repo);
            self.rate_limits.observe(&bucket, info);
        }
    }

    /// Isolation key for `repo`'s credential.
    pub fn rate_limit_bucket(&self, repo: &RepositoryId) -> String {
        self.auth
            .as_ref()
            .map(|auth| auth.rate_limit_bucket(repo))
            .unwrap_or_else(|| ANON_CACHE_DISCRIMINANT.to_string())
    }

    /// Persistent bucket snapshot for `owner/repo`, if the reset is still ahead.
    pub fn rate_limit_for_repo(&self, owner: &str, repo: &str) -> Option<RateLimitInfo> {
        self.rate_limit_for_repo_at(owner, repo, Utc::now())
    }

    /// [`Self::rate_limit_for_repo`] at a caller-supplied instant.
    pub fn rate_limit_for_repo_at(
        &self,
        owner: &str,
        repo: &str,
        now: DateTime<Utc>,
    ) -> Option<RateLimitInfo> {
        let identity = RepositoryId {
            owner: owner.to_string(),
            repo: repo.to_string(),
        };
        let bucket = self.rate_limit_bucket(&identity);
        self.rate_limits.current(&bucket, now)
    }

    /// Budget tier for `owner/repo` at `now`.
    pub fn rate_limit_budget_tier(
        &self,
        owner: &str,
        repo: &str,
        now: DateTime<Utc>,
    ) -> RateLimitBudgetTier {
        let identity = RepositoryId {
            owner: owner.to_string(),
            repo: repo.to_string(),
        };
        let bucket = self.rate_limit_bucket(&identity);
        self.rate_limits.tier(&bucket, now)
    }

    /// Warn once per `(bucket, reset, tier)` when shedding work.
    pub fn warn_rate_limit_shed(
        &self,
        owner: &str,
        repo: &str,
        now: DateTime<Utc>,
        tier: RateLimitBudgetTier,
        action: &str,
    ) {
        let identity = RepositoryId {
            owner: owner.to_string(),
            repo: repo.to_string(),
        };
        let bucket = self.rate_limit_bucket(&identity);
        let reset_at_unix = self
            .rate_limits
            .current(&bucket, now)
            .map(|info| info.reset_at_unix)
            .unwrap_or(0);
        if self
            .rate_limits
            .should_warn(&bucket, reset_at_unix, tier, now.timestamp())
        {
            tracing::warn!(
                target: "caduceus",
                bucket = bucket,
                owner = owner,
                repo = repo,
                tier = ?tier,
                reset_at_unix = reset_at_unix,
                "github rate-limit budget low; {action}"
            );
        }
    }

    /// Seconds until the bucket reset, floored at 1 when exhausted.
    pub fn rate_limit_reset_after(&self, owner: &str, repo: &str, now: DateTime<Utc>) -> u64 {
        self.rate_limit_for_repo_at(owner, repo, now)
            .map(|info| {
                info.reset_at(now)
                    .signed_duration_since(now)
                    .num_seconds()
                    .max(1) as u64
            })
            .unwrap_or(60)
    }

    pub fn cache(&self) -> Arc<HttpCache> {
        Arc::clone(&self.cache)
    }

    /// Cached API discovery result when still within TTL and `max_pages`.
    pub fn cached_discovery(&self, max_pages: usize) -> Option<Vec<String>> {
        let ttl = self
            .discovery_ttl
            .lock()
            .ok()
            .map(|guard| *guard)
            .unwrap_or(DISCOVERY_CACHE_TTL);
        let guard = self.discovery_cache.lock().ok()?;
        let cached = guard.as_ref()?;
        if cached.max_pages != max_pages || cached.cached_at.elapsed() >= ttl {
            return None;
        }
        Some(cached.repos.clone())
    }

    /// Remember a successful discovery listing. Errors are never stored.
    pub fn store_discovery(&self, max_pages: usize, repos: Vec<String>) {
        if let Ok(mut guard) = self.discovery_cache.lock() {
            *guard = Some(CachedDiscovery {
                repos,
                max_pages,
                cached_at: Instant::now(),
            });
        }
    }

    /// Drop the in-memory discovery listing (tests / max_pages change).
    pub fn clear_discovery_cache(&self) {
        if let Ok(mut guard) = self.discovery_cache.lock() {
            *guard = None;
        }
    }

    /// Force the discovery TTL to expire on the next lookup (tests).
    #[cfg(feature = "test-seams")]
    pub fn expire_discovery_cache_for_tests(&self) {
        if let Ok(mut ttl) = self.discovery_ttl.lock() {
            *ttl = Duration::ZERO;
        }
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
