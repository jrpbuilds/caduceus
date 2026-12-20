//! Typed GitHub API HTTP client and request methods.

use std::sync::Arc;
use std::time::Duration;

use reqwest::header::{HeaderMap, HeaderName, HeaderValue, ACCEPT, AUTHORIZATION, USER_AGENT};
use reqwest::redirect::Policy;
use url::Url;

use crate::infra::config::{AuthResolution, Config, OsEnv};
use crate::infra::error::{CaduceusError, CaduceusResult};

use super::app_provider::GitHubAppProvider;
use super::auth::{AuthProvider, StaticTokenProvider, ANON_CACHE_DISCRIMINANT};
use super::cache::{cache_key, inert_cache, is_valid_etag, CacheEntry, HttpCache};
use super::http_helpers::{
    header_value, join_path, map_status_with_headers, read_bounded_body, same_origin, split_query,
    ACCEPT_VALUE, BODY_TOO_LARGE_SENTINEL, CONNECT_TIMEOUT_SECONDS, GITHUB_API_VERSION_VALUE,
    MAX_BODY_BYTES, MAX_REDIRECTS, USER_AGENT_PREFIX,
};
use super::response::Response;
/// Typed HTTP client. Owns the underlying reqwest::Client, the
/// resolved token, the persistent ETag cache, and the
/// redirect/timeout policies.
#[derive(Debug)]
pub struct Client {
    base_url: Url,
    auth: Option<Arc<dyn AuthProvider>>,
    timeout: Duration,
    cache: Arc<HttpCache>,
    inner: reqwest::Client,
}

/// Build the auth provider for a config: a configured
/// `github_app` block yields a [`GitHubAppProvider`] (minting
/// per-installation tokens against `base_url`); otherwise the
/// static token chain yields a [`StaticTokenProvider`].
///
/// Failure semantics split by credential kind: with a
/// `github_app` block configured, resolution or construction
/// failure is a hard `Err` — degrading to no-auth would send
/// every request unauthenticated (anonymous rate-limit 403s)
/// behind a single startup warning, and the tick would loop
/// forever looking like a GitHub outage (the live activation
/// failure this guards). The git pipe already fails closed on
/// the same condition (slice 3); the HTTP client now matches
/// it. Without a `github_app` block, static-chain resolution
/// failure keeps the pre-App behaviour: warn and continue
/// unauthenticated — `caduceus doctor` surfaces the cause.
fn auth_from_config(cfg: &Config, base_url: &Url) -> CaduceusResult<Option<Arc<dyn AuthProvider>>> {
    match cfg.resolve_auth_plan(&OsEnv) {
        Ok(AuthResolution::App {
            config,
            private_key_pem,
        }) => {
            let provider = GitHubAppProvider::new(&config, &private_key_pem, base_url.as_str())?;
            Ok(Some(Arc::new(provider) as Arc<dyn AuthProvider>))
        }
        Ok(AuthResolution::Static(resolved)) => {
            crate::infra::error::register_secret_value(&resolved.token);
            Ok(StaticTokenProvider::from_optional_token(Some(
                resolved.token,
            )))
        }
        Err(err) => {
            if cfg.github_app.is_some() {
                Err(err)
            } else {
                tracing::warn!(error = %err, "github token resolution failed; continuing without auth");
                Ok(None)
            }
        }
    }
}

/// Build only the GitHub App provider for a config (the git
/// credential pipe's source). `None` when no `github_app` block
/// is configured OR when the block is present but the provider
/// cannot be constructed (PEM load / key parse failure,
/// unparseable `api_base`) — callers must distinguish the two
/// via `cfg.github_app` rather than treating `None` alone as
/// "no App auth" (the git pipe fails closed in the broken
/// case instead of falling back to the seeded PAT). The HTTP
/// client surfaces an unparseable `api_base` itself.
pub(crate) fn app_provider_from_config(cfg: &Config) -> Option<Arc<dyn AuthProvider>> {
    cfg.github_app.as_ref()?;
    let base_url = Url::parse(&cfg.api_base).ok()?;
    // Construction failure collapses to `None`; with
    // `cfg.github_app` present callers read that as broken-App
    // (fail closed), per the doc contract above. Log the cause
    // here: this is the only place it reaches the logs for
    // callers that swallow the result.
    match auth_from_config(cfg, &base_url) {
        Ok(provider) => provider,
        Err(err) => {
            tracing::warn!(error = %err, "github_app provider construction failed; git credential pipe failing closed");
            None
        }
    }
}

/// Extract the repository named by a `…/repos/{owner}/{repo}/…`
/// URL path (tolerating an `api_base` path prefix). `None` for
/// non-repository URLs.
fn repo_from_url(url: &Url) -> Option<crate::review::RepositoryId> {
    let segments: Vec<&str> = url.path_segments()?.collect();
    let start = segments.windows(3).position(|w| w[0] == "repos")?;
    Some(crate::review::RepositoryId {
        owner: segments[start + 1].to_string(),
        repo: segments[start + 2].to_string(),
    })
}

/// Repository identity for `url`: the parsed
/// `/repos/{owner}/{repo}` identity wins; `hint` fills in only
/// when the path names its repository without an owner/repo
/// pair (numeric pagination URLs). Shared by credential
/// resolution and the 401-refresh lane so both resolve the
/// identical repository. A partially-empty parsed identity is
/// NOT masked by the hint.
fn repo_identity_for_url(
    url: &Url,
    hint: Option<&crate::review::RepositoryId>,
) -> crate::review::RepositoryId {
    match repo_from_url(url) {
        Some(repo) if !repo.owner.is_empty() || !repo.repo.is_empty() => repo,
        _ => hint
            .cloned()
            .unwrap_or_else(|| crate::review::RepositoryId {
                owner: String::new(),
                repo: String::new(),
            }),
    }
}

/// True when the URL path carries a `repos` segment followed
/// by at least one more segment — i.e. the request was meant
/// for a repository even if [`repo_from_url`] could not
/// extract owner/repo from it. Terminal-`repos` listing
/// endpoints (`/user/repos`, `/orgs/{org}/repos`) are not
/// repository requests and stay out of the refusal lane.
fn path_has_repos_segment(url: &Url) -> bool {
    url.path_segments()
        .map(|segments| {
            let segments: Vec<&str> = segments.collect();
            segments.windows(2).any(|pair| pair[0] == "repos")
        })
        .unwrap_or(false)
}

/// True when the URL path carries a `repositories` segment
/// followed by a numeric repository id — the shape GitHub uses
/// for `Link: rel="next"` pagination URLs of `/repos/{owner}/
/// {repo}/…` lists (`/repositories/{id}/…`). Such paths name a
/// repository by number only, so [`repo_from_url`] cannot
/// extract an identity from them; terminal-`repositories`
/// endpoints (`/search/repositories`) carry no following
/// segment and stay out of the refusal lane.
fn path_has_repositories_segment(url: &Url) -> bool {
    url.path_segments()
        .map(|segments| {
            let segments: Vec<&str> = segments.collect();
            segments.windows(2).any(|pair| {
                pair[0] == "repositories"
                    && !pair[1].is_empty()
                    && pair[1].chars().all(|c| c.is_ascii_digit())
            })
        })
        .unwrap_or(false)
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

    /// Bearer credential for the repository named by `url`'s
    /// `/repos/{owner}/{repo}/…` path, resolved asynchronously
    /// through the configured provider. URLs without a repo
    /// segment resolve against an empty identity — under a
    /// GitHub App provider that fails closed (no credential)
    /// unless an installation is pinned.
    ///
    /// Under a GitHub App provider, any repository request
    /// that resolves no credential is refused with an error
    /// instead of going out unauthenticated — whatever the
    /// reason resolution yielded none: an unparseable
    /// repository (a `repos` segment with no owner/repo), a
    /// repository owned by no installation, or a failed
    /// mint/resolve/exchange inside the provider. The
    /// anonymous rate-limit 403 loop is indistinguishable
    /// from a GitHub outage in the logs, so the request never
    /// leaves the process (#689). A pinned installation
    /// answers the empty identity, so pinned configs keep
    /// carriage everywhere; genuinely non-repository URLs
    /// keep the quiet fail-closed path (no credential, no
    /// error), and static providers are unaffected.
    async fn bearer_for_url(
        &self,
        url: &Url,
        hint: Option<&crate::review::RepositoryId>,
    ) -> CaduceusResult<Option<String>> {
        let Some(auth) = self.auth.as_ref() else {
            return Ok(None);
        };
        // Parsed-URL identity always wins. The caller-supplied
        // hint is a fallback for URLs that name their repository
        // without an owner/repo pair — `Link: rel="next"`
        // pagination serializes as `/repositories/{id}/…`, which
        // `repo_from_url` cannot parse (CAD-152). A partially
        // empty parsed identity is NOT masked by the hint: it
        // stays on the refusal lane below.
        let repo = repo_identity_for_url(url, hint);
        let token = auth.bearer_for_repo(&repo).await;
        // A repository URL that resolves no credential goes out
        // unauthenticated — the anonymous rate-limit 403 loop.
        // Construction guarantees an App provider exists when
        // github_app is configured, so `None` here means
        // provider-side resolution failed for this repo; name it
        // instead of failing silently. (Empty-identity / non-repo
        // URLs keep the quiet fail-closed path.)
        if token.is_none() && (!repo.owner.is_empty() || !repo.repo.is_empty()) {
            tracing::warn!(
                event = "github_app_token_resolution_none",
                owner = repo.owner,
                repo = repo.repo,
                "no installation credential resolved for repository; refusing unauthenticated request under App auth"
            );
        }
        // Under App auth, a repository request with no
        // credential never leaves the process — whatever the
        // reason resolution yielded none: an unparseable
        // repository (`repos` segment present, no owner/repo
        // — #689 residual (a)), a repository owned by no
        // installation, an empty owner/repo part (the
        // provider fails those closed locally, without HTTP
        // or a log line), or a failed mint/resolve/exchange
        // inside the provider. Each refusal names the path
        // (and repo, when parsed) so the caller's error log
        // makes the cause diagnosable in one line. Genuinely
        // non-repository URLs (no identity, no `repos`
        // segment) keep the quiet fail-closed path below —
        // pinned slice-2 behavior for credential-free calls.
        if token.is_none() && auth.is_github_app() {
            if repo.owner.is_empty() && repo.repo.is_empty() && path_has_repos_segment(url) {
                return Err(CaduceusError::Other(format!(
                    "github_app: cannot parse repository from API URL path {}; \
                     refusing unauthenticated request",
                    url.path()
                )));
            }
            // Numeric-repository paths (`/repositories/{id}/…`)
            // name a repository by id only: no identity parses,
            // and without a caller hint no credential can
            // resolve. Refuse loudly instead of sending the
            // request unauthenticated — this is the CAD-152
            // pagination shape, and the refusal is the safety
            // net for any paginator that forgets its hint.
            // Hop-0 only by construction: this fn runs solely
            // from `attach_bearer`, which `get_url` calls at
            // hop 0 — redirect hops (e.g. repository-transfer
            // 301s to `/repositories/{id}`) never reach here, so
            // transfer detection is unaffected.
            if repo.owner.is_empty() && repo.repo.is_empty() && path_has_repositories_segment(url) {
                return Err(CaduceusError::Other(format!(
                    "github_app: refusing unauthenticated request to \
                     numeric-repository path {}; no credential can be \
                     resolved without a caller-supplied repository \
                     identity",
                    url.path()
                )));
            }
            if !repo.owner.is_empty() || !repo.repo.is_empty() {
                return Err(CaduceusError::Other(format!(
                    "github_app: no installation credential resolved for {}/{}; \
                     refusing unauthenticated request to {}",
                    repo.owner,
                    repo.repo,
                    url.path()
                )));
            }
        }
        Ok(token)
    }

    /// Whether this client's credential is a GitHub App
    /// provider (per-installation minting) — the providers
    /// whose silent unauthenticated fallback the transport
    /// must never permit (#689).
    fn is_github_app_auth(&self) -> bool {
        self.auth.as_ref().is_some_and(|auth| auth.is_github_app())
    }

    /// Attach the resolved bearer credential for `url` to
    /// `headers`, returning the token attached (if any) so
    /// callers can drive the 401 refresh lane (R29/S3.1a).
    /// Same-origin only: credentials are never sent
    /// off-origin. Under a GitHub App provider a cross-origin
    /// request is refused with an error rather than sent
    /// unauthenticated (#689 residual (b)) — previously the
    /// origin gate skipped credential attachment silently,
    /// reproducing the anonymous 403 loop with no provider
    /// warning. Other providers keep the quiet legacy skip.
    async fn attach_bearer(
        &self,
        headers: &mut HeaderMap,
        url: &Url,
        hint: Option<&crate::review::RepositoryId>,
    ) -> CaduceusResult<Option<String>> {
        if same_origin(&self.base_url, url) {
            let token = self.bearer_for_url(url, hint).await?;
            if let Some(token) = &token {
                headers.insert(AUTHORIZATION, header_value(&format!("Bearer {token}")));
            }
            return Ok(token);
        }
        if self.is_github_app_auth() {
            return Err(CaduceusError::Other(format!(
                "github_app: refusing cross-origin request to {}://{} \
                 (api_base is {}://{}); credentials are never sent off-origin \
                 and no unauthenticated fallback is permitted",
                url.scheme(),
                url.host_str().unwrap_or("?"),
                self.base_url.scheme(),
                self.base_url.host_str().unwrap_or("?")
            )));
        }
        Ok(None)
    }

    /// Refresh-once lane for a 401 (R29/S3.1a): under App auth,
    /// invalidate the installation token that produced
    /// `rejected` and resolve a fresh credential for `url`'s
    /// repository. Returns `None` — the caller surfaces the
    /// original 401 — for non-App providers (the PAT path is
    /// unchanged), when the provider cannot mint a replacement
    /// (the mint endpoint itself is never retried), or when
    /// the replacement equals `rejected`. Never logs
    /// credential material.
    async fn refreshed_bearer_after_401(
        &self,
        url: &Url,
        hint: Option<&crate::review::RepositoryId>,
        rejected: &str,
    ) -> Option<String> {
        if !self.is_github_app_auth() {
            return None;
        }
        let auth = self.auth.as_ref()?;
        let repo = repo_identity_for_url(url, hint);
        let fresh = auth.bearer_after_rejection(&repo, rejected).await?;
        if fresh == rejected {
            return None;
        }
        tracing::warn!(
            event = "github_app_401_refresh",
            path = url.path(),
            "401 on App-authenticated request; refreshed installation credential for one retry"
        );
        Some(fresh)
    }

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

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed(path: &str) -> Url {
        Url::parse(&format!("https://api.github.com{path}")).expect("test url parses")
    }

    #[test]
    fn repo_from_url_extracts_owner_and_repo() {
        let repo = repo_from_url(&parsed("/repos/octocat/hello-world/issues/7/comments"))
            .expect("repo path parses");
        assert_eq!(repo.owner, "octocat");
        assert_eq!(repo.repo, "hello-world");
    }

    #[test]
    fn repo_from_url_exact_repo_path() {
        let repo = repo_from_url(&parsed("/repos/octocat/hello-world")).expect("exact path parses");
        assert_eq!(
            (repo.owner.as_str(), repo.repo.as_str()),
            ("octocat", "hello-world")
        );
    }

    #[test]
    fn repo_from_url_tolerates_api_base_prefix() {
        let repo = repo_from_url(&parsed("/api/v3/repos/octocat/hello-world/pulls"))
            .expect("prefixed path parses");
        assert_eq!(
            (repo.owner.as_str(), repo.repo.as_str()),
            ("octocat", "hello-world")
        );
    }

    #[test]
    fn repo_from_url_none_for_non_repo_paths() {
        assert!(repo_from_url(&parsed("/user")).is_none());
        assert!(repo_from_url(&parsed("/")).is_none());
    }

    #[test]
    fn repo_from_url_none_without_repo_segment() {
        assert!(repo_from_url(&parsed("/repos/octocat")).is_none());
        assert!(repo_from_url(&parsed("/repos")).is_none());
    }

    #[test]
    fn path_has_repos_segment_requires_a_following_segment() {
        // Repository-intent shapes (refusal lane under App auth).
        assert!(path_has_repos_segment(&parsed("/repos/onlyowner")));
        assert!(path_has_repos_segment(&parsed("/repos/o/r/pulls")));
        // Terminal-`repos` listing endpoints are not repository
        // requests (quiet lane preserved).
        assert!(!path_has_repos_segment(&parsed("/user/repos")));
        assert!(!path_has_repos_segment(&parsed("/orgs/foo/repos")));
        assert!(!path_has_repos_segment(&parsed("/users/foo/repos")));
        assert!(!path_has_repos_segment(&parsed("/repos")));
        assert!(!path_has_repos_segment(&parsed("/user")));
    }

    #[test]
    fn path_has_repositories_segment_requires_numeric_id() {
        // CAD-152 numeric pagination shape (refusal lane under
        // App auth when no hint supplies an identity).
        assert!(path_has_repositories_segment(&parsed(
            "/repositories/1298625952/pulls"
        )));
        assert!(path_has_repositories_segment(&parsed(
            "/api/v3/repositories/42/issues/7/comments"
        )));
        assert!(path_has_repositories_segment(&parsed(
            "/repositories/1298625952"
        )));
        // Terminal-`repositories` endpoints are not repository
        // requests (quiet lane preserved).
        assert!(!path_has_repositories_segment(&parsed(
            "/search/repositories"
        )));
        assert!(!path_has_repositories_segment(&parsed("/repositories")));
        // Non-numeric following segments are not repository ids.
        assert!(!path_has_repositories_segment(&parsed(
            "/repositories/abc/pulls"
        )));
        assert!(!path_has_repositories_segment(&parsed("/repos/o/r/pulls")));
        assert!(!path_has_repositories_segment(&parsed("/user/repos")));
    }
}
