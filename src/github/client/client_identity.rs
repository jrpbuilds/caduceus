//! Auth-provider construction, repository-identity parsing, and the
//! client's bearer-credential transport helpers.

use std::sync::Arc;

use reqwest::header::{HeaderMap, AUTHORIZATION};
use url::Url;

use crate::infra::config::{AuthResolution, Config, OsEnv};
use crate::infra::error::{CaduceusError, CaduceusResult};

use super::app_provider::GitHubAppProvider;
use super::auth::{AuthProvider, StaticTokenProvider};
use super::client_core::Client;
use super::http_helpers::{header_value, same_origin};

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
pub(super) fn auth_from_config(
    cfg: &Config,
    base_url: &Url,
) -> CaduceusResult<Option<Arc<dyn AuthProvider>>> {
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
pub fn repo_from_url(url: &Url) -> Option<crate::review::RepositoryId> {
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
pub fn path_has_repos_segment(url: &Url) -> bool {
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

    /// Refresh-once lane for a 401 (R29/S3.1a): under App auth,
    /// invalidate the installation token that produced
    /// `rejected` and resolve a fresh credential for `url`'s
    /// repository. Returns `None` — the caller surfaces the
    /// original 401 — for non-App providers (the PAT path is
    /// unchanged), when the provider cannot mint a replacement
    /// (the mint endpoint itself is never retried), or when
    /// the replacement equals `rejected`. Never logs
    /// credential material.
    pub(super) async fn refreshed_bearer_after_401(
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
}
