//! Typed GitHub API HTTP client and request methods.

use std::sync::Arc;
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

/// Typed HTTP client. Owns the underlying reqwest::Client, the
/// resolved token, the persistent ETag cache, and the
/// redirect/timeout policies.
#[derive(Debug)]
pub struct Client {
    pub(super) base_url: Url,
    pub(super) auth: Option<Arc<dyn AuthProvider>>,
    pub(super) timeout: Duration,
    pub(super) cache: Arc<HttpCache>,
    pub(super) inner: reqwest::Client,
}

impl Client {
    /// Build an inert [`Client`] with just a base URL. Intended
    /// for type-only call sites (e.g. tests that wire a client
    /// through a helper but never make an HTTP request). The
    /// resulting client is *not* usable for real I/O — the cache
    /// and inner reqwest client are not initialised. Use
    /// [`Client::with_config`] (or [`Client::with_cache`]) for
    /// production.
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
        }
    }

    /// Construct a client from the daemon config. Loads or creates
    /// the persistent cache; configures the reqwest client with the
    /// 10-second connect timeout and the configured overall request
    /// timeout; disables automatic redirects (the daemon walks them
    /// itself so it can enforce the same-host policy). A configured
    /// `github_app` block that cannot be built (key env var absent,
    /// key file unreadable or unparseable) is a hard error — see
    /// `auth_from_config`.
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
        })
    }

    /// Build a client with a caller-supplied cache (tests use this
    /// to point at a temporary directory).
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
        })
    }

    /// Expose the persistent cache for callers that need to
    /// pre-populate or inspect it (test seam).
    pub fn cache(&self) -> Arc<HttpCache> {
        Arc::clone(&self.cache)
    }

    /// The configured API base URL.
    pub fn base_url(&self) -> &Url {
        &self.base_url
    }

    /// The configured per-request timeout.
    pub fn timeout(&self) -> Duration {
        self.timeout
    }

    /// The resolved GitHub token, if any. Legacy test shim:
    /// repo-agnostic callers only (existing tests); new code should
    /// use [`Client::token_for`] or
    /// [`Client::token_for_repo_async`]. Under a GitHub App
    /// provider this always returns `None` — the sync path cannot
    /// mint or exchange, even when an installation is pinned.
    pub fn token(&self) -> Option<&str> {
        self.bearer_token()
    }

    /// Bearer credential for `repo` from the configured auth
    /// provider, if any. Synchronous: for a GitHub App provider
    /// this cannot mint or exchange, so use
    /// [`Client::token_for_repo_async`] there.
    pub fn token_for(&self, repo: &crate::review::RepositoryId) -> Option<&str> {
        self.auth.as_ref().and_then(|a| a.bearer(repo))
    }

    /// Bearer credential for `repo`, resolving asynchronously
    /// (minting/exchanging an installation token under a GitHub
    /// App provider). `None` when no credential is available for
    /// that repo — never another repo's credential.
    pub async fn token_for_repo_async(&self, repo: &crate::review::RepositoryId) -> Option<String> {
        match self.auth.as_ref() {
            Some(auth) => auth.bearer_for_repo(repo).await,
            None => None,
        }
    }

    /// Repositories visible to a GitHub App credential, for
    /// API-based discovery. `Ok(None)` when the configured
    /// credential cannot answer discovery (static token or no
    /// auth — callers keep the legacy `/user/repos` path, which
    /// App credentials cannot use); `Ok(Some(repos))` under a
    /// GitHub App provider; `Err` when App discovery was
    /// attempted and failed.
    pub async fn github_app_accessible_repos(
        &self,
        max_pages: usize,
    ) -> CaduceusResult<Option<Vec<String>>> {
        match self.auth.as_ref() {
            Some(auth) => auth.accessible_repos(max_pages).await,
            None => Ok(None),
        }
    }

    /// Bot login (`<app-slug>[bot]`) when the credential is a
    /// GitHub App; `Ok(None)` for static/no-auth credentials.
    /// Derived from the active App credentials, never from wire
    /// data (S3.4a bot-hygiene identity source; S3.4b excludes
    /// by payload account type and does not consume this
    /// derivation).
    pub async fn bot_login(&self) -> CaduceusResult<Option<String>> {
        match self.auth.as_ref() {
            Some(auth) => auth.bot_login().await,
            None => Ok(None),
        }
    }

    /// Git-transport username from the configured auth provider
    /// (`Some("token")` for PAT, `Some("x-access-token")` for a
    /// GitHub App provider).
    pub fn git_username(&self) -> Option<&str> {
        self.auth.as_ref().and_then(|a| a.git_username())
    }

    /// Cache namespace for the configured credential, or
    /// [`ANON_CACHE_DISCRIMINANT`] when unauthenticated.
    pub fn cache_auth_discriminant(&self) -> &str {
        self.auth
            .as_ref()
            .map(|a| a.cache_discriminant())
            .unwrap_or(ANON_CACHE_DISCRIMINANT)
    }

    /// Synchronous repo-less bearer for the legacy [`Client::token`]
    /// shim: resolved against an empty repository identity.
    /// `StaticTokenProvider` ignores the repo; a GitHub App
    /// provider's sync path is always `None`, so this is `None`
    /// under App auth even when an installation is pinned.
    /// Transport code must use [`Client::bearer_for_url`].
    fn bearer_token(&self) -> Option<&str> {
        self.auth.as_ref().and_then(|a| {
            a.bearer(&crate::review::RepositoryId {
                owner: String::new(),
                repo: String::new(),
            })
        })
    }
}
