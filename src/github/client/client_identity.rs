//! Auth-provider construction, repository-identity parsing, and the
//! client's bearer-credential transport helpers.

use std::sync::Arc;

use reqwest::header::{HeaderMap, AUTHORIZATION};
use url::Url;

use crate::infra::config::{AuthResolution, Config, OsEnv};
use crate::infra::error::{CaduceusError, CaduceusResult};

use super::app_provider::GitHubAppProvider;
use super::auth::{AuthProvider, StaticTokenProvider};
use super::cache::HttpCache;
use super::client_core::Client;
use super::http_helpers::{header_value, same_origin};
use super::rate_limit::RateLimitTracker;

/// Auth provider for a config: `github_app` yields a
/// [`GitHubAppProvider`]; otherwise the static token chain
/// yields a [`StaticTokenProvider`].
///
/// A configured `github_app` block that fails to resolve or
/// build is a hard `Err` — degrading to no-auth would send
/// requests unauthenticated, and the anonymous rate-limit 403
/// loop is indistinguishable from a GitHub outage in the logs.
/// Without a block, static-chain failure warns and continues
/// unauthenticated; `caduceus doctor` surfaces the cause.
pub(super) fn auth_from_config(
    cfg: &Config,
    base_url: &Url,
    cache: Arc<HttpCache>,
    rate_limits: Arc<RateLimitTracker>,
) -> CaduceusResult<Option<Arc<dyn AuthProvider>>> {
    match cfg.resolve_auth_plan(&OsEnv) {
        Ok(AuthResolution::App {
            config,
            private_key_pem,
        }) => {
            let provider = GitHubAppProvider::with_shared_cache(
                &config,
                &private_key_pem,
                base_url.as_str(),
                cache,
                Some(rate_limits),
            )?;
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

/// GitHub App provider only (git credential pipe). `None` means
/// no `github_app` block OR a broken one (PEM/key/`api_base`
/// failure); callers distinguish via `cfg.github_app` — the
/// pipe fails closed on broken rather than falling back to the
/// seeded PAT.
pub(crate) fn app_provider_from_config(cfg: &Config) -> Option<Arc<dyn AuthProvider>> {
    cfg.github_app.as_ref()?;
    let base_url = Url::parse(&cfg.api_base).ok()?;
    // Log here: callers swallow the result, so this is the only
    // place the construction cause reaches the logs.
    let cache = Arc::new(super::cache::inert_cache());
    match auth_from_config(cfg, &base_url, cache, Arc::new(RateLimitTracker::new())) {
        Ok(provider) => provider,
        Err(err) => {
            tracing::warn!(error = %err, "github_app provider construction failed; git credential pipe failing closed");
            None
        }
    }
}

pub fn repo_from_url(url: &Url) -> Option<crate::review::RepositoryId> {
    let segments: Vec<&str> = url.path_segments()?.collect();
    let start = segments.windows(3).position(|w| w[0] == "repos")?;
    Some(crate::review::RepositoryId {
        owner: segments[start + 1].to_string(),
        repo: segments[start + 2].to_string(),
    })
}

/// Parsed `/repos/{owner}/{repo}` identity wins; `hint` fills
/// in only when the path names a repo without an owner/repo
/// pair. A partially-empty parsed identity is not masked.
/// Credential and 401-refresh resolution share this so both
/// resolve the identical repo.
pub(super) fn repo_identity_for_url(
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

/// True when a `repos` segment has a following segment: the
/// request targeted a repo even if [`repo_from_url`] could not
/// parse it. Terminal listings (`/user/repos`) stay out of the
/// refusal lane.
pub fn path_has_repos_segment(url: &Url) -> bool {
    url.path_segments()
        .map(|segments| {
            let segments: Vec<&str> = segments.collect();
            segments.windows(2).any(|pair| pair[0] == "repos")
        })
        .unwrap_or(false)
}

/// True for numeric-repo pagination paths (`/repositories/{id}/…`),
/// whose repo [`repo_from_url`] cannot parse. Terminal
/// `repositories` endpoints stay out of the refusal lane.
pub fn path_has_repositories_segment(url: &Url) -> bool {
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
    /// Bearer for `url`'s repo, resolved async. Non-repo URLs
    /// resolve against an empty identity (fail-closed under App
    /// auth unless an installation is pinned).
    ///
    /// Under App auth, a repo request resolving no credential is
    /// refused instead of sent unauthenticated — the anonymous
    /// 403 loop is indistinguishable from an outage in the logs.
    /// Pinned installations answer the empty identity; static
    /// providers are unaffected.
    async fn bearer_for_url(
        &self,
        url: &Url,
        hint: Option<&crate::review::RepositoryId>,
    ) -> CaduceusResult<Option<String>> {
        let Some(auth) = self.auth.as_ref() else {
            return Ok(None);
        };
        let repo = repo_identity_for_url(url, hint);
        let token = auth.bearer_for_repo(&repo).await?;
        if token.is_none() && (!repo.owner.is_empty() || !repo.repo.is_empty()) {
            tracing::warn!(
                event = "github_app_token_resolution_none",
                owner = repo.owner,
                repo = repo.repo,
                "no installation credential resolved for repository; refusing unauthenticated request under App auth"
            );
        }
        if token.is_none() && auth.is_github_app() {
            if repo.owner.is_empty() && repo.repo.is_empty() && path_has_repos_segment(url) {
                return Err(CaduceusError::Other(format!(
                    "github_app: cannot parse repository from API URL path {}; \
                     refusing unauthenticated request",
                    url.path()
                )));
            }
            // Numeric-repo path: no identity parses, so no
            // credential resolves without a hint. Hop-0 only
            // (via `attach_bearer` from `get_url`); redirect
            // hops never reach here.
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

    /// App providers must never fall back unauthenticated.
    fn is_github_app_auth(&self) -> bool {
        self.auth.as_ref().is_some_and(|auth| auth.is_github_app())
    }

    /// Attach `url`'s bearer to `headers`, returning the token
    /// attached so callers can drive the 401 refresh lane.
    /// Same-origin only. Under App auth a cross-origin request
    /// is refused rather than sent unauthenticated; other
    /// providers keep the quiet skip.
    pub(super) async fn attach_bearer(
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

    /// Refresh-once after a 401: under App auth, evict
    /// `rejected` and resolve a fresh credential for `url`'s
    /// repo. `None` (caller surfaces the original 401) for
    /// non-App providers, when no replacement can be minted
    /// (the mint endpoint is never retried), or when it equals
    /// `rejected`. Never logs credentials.
    pub(super) async fn refreshed_bearer_after_401(
        &self,
        url: &Url,
        hint: Option<&crate::review::RepositoryId>,
        rejected: &str,
    ) -> CaduceusResult<Option<String>> {
        if !self.is_github_app_auth() {
            return Ok(None);
        }
        let Some(auth) = self.auth.as_ref() else {
            return Ok(None);
        };
        let repo = repo_identity_for_url(url, hint);
        let Some(fresh) = auth.bearer_after_rejection(&repo, rejected).await? else {
            return Ok(None);
        };
        if fresh == rejected {
            return Ok(None);
        }
        tracing::warn!(
            event = "github_app_401_refresh",
            path = url.path(),
            "401 on App-authenticated request; refreshed installation credential for one retry"
        );
        Ok(Some(fresh))
    }
}
