//! GitHub auth seam.
//!
//! [`AuthProvider`] abstracts how the HTTP client obtains a bearer
//! token. Two implementations exist: [`StaticTokenProvider`]
//! (today's PAT resolution chain, repo-agnostic) and
//! `GitHubAppProvider` (per-installation tokens minted from a
//! GitHub App JWT; see `app_provider.rs`).

use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use sha2::{Digest, Sha256};

use crate::infra::error::CaduceusResult;
use crate::review::RepositoryId;

/// Cache discriminant for unauthenticated clients.
pub const ANON_CACHE_DISCRIMINANT: &str = "anon";

/// Boxed future for [`AuthProvider::accessible_repos`].
pub type AccessibleReposFuture<'a> =
    Pin<Box<dyn Future<Output = CaduceusResult<Option<Vec<String>>>> + Send + 'a>>;

/// Boxed future for [`AuthProvider::bot_login`].
pub type BotLoginFuture<'a> =
    Pin<Box<dyn Future<Output = CaduceusResult<Option<String>>> + Send + 'a>>;

/// Seam-forward GitHub auth. Implementations must never log the
/// bearer returned here.
pub trait AuthProvider: Send + Sync + fmt::Debug {
    /// Bearer credential for `repo`, synchronously. `None` = send
    /// no Authorization header. Providers whose credential must be
    /// minted or exchanged over HTTP (GitHub App) can only answer
    /// this from cache; the transport uses
    /// [`AuthProvider::bearer_for_repo`] instead.
    fn bearer(&self, repo: &RepositoryId) -> Option<&str>;

    /// Bearer credential for `repo`, resolving (and if necessary
    /// minting/exchanging) the credential asynchronously. The
    /// default wraps the synchronous [`AuthProvider::bearer`].
    /// Implementations return `Ok(None)` when no credential is
    /// available for the repo — never another repo's credential.
    /// Typed failures such as [`crate::infra::error::CaduceusError::RateLimited`]
    /// surface as `Err` so callers can back off instead of treating
    /// the miss as an auth refusal.
    fn bearer_for_repo<'a>(
        &'a self,
        repo: &'a RepositoryId,
    ) -> Pin<Box<dyn Future<Output = CaduceusResult<Option<String>>> + Send + 'a>> {
        Box::pin(async move { Ok(self.bearer(repo).map(str::to_owned)) })
    }

    /// Credential for `repo` after the server refused
    /// `rejected` with 401: invalidate the cached credential
    /// that produced `rejected` and resolve a fresh one
    /// (refresh-retry-once). The default returns
    /// `Ok(None)` — a static credential has nothing to rotate, so
    /// PAT requests surface the 401 unchanged. Implementations
    /// must never return `rejected` itself; the transport
    /// treats an equal return as "no refresh".
    fn bearer_after_rejection<'a>(
        &'a self,
        _repo: &'a RepositoryId,
        _rejected: &'a str,
    ) -> Pin<Box<dyn Future<Output = CaduceusResult<Option<String>>> + Send + 'a>> {
        Box::pin(async move { Ok(None) })
    }

    /// Repositories visible to this credential, for API-based
    /// repo discovery when no explicit repo list is configured.
    /// `max_pages` is the caller's configured discovery page
    /// budget (`discovery_max_pages`), honored the same way the
    /// legacy `/user/repos` path honors it. `Ok(None)` = this
    /// provider cannot answer discovery (static-token
    /// credentials keep the legacy `/user/repos` path;
    /// installation tokens are rejected there outright).
    /// `Ok(Some(repos))` = non-archived full names from
    /// App-native discovery. `Err` = discovery was attempted
    /// and failed.
    fn accessible_repos<'a>(&'a self, _max_pages: usize) -> AccessibleReposFuture<'a> {
        Box::pin(async { Ok(None) })
    }

    /// Bot login (`<app-slug>[bot]`) for this credential when it
    /// is a GitHub App; `Ok(None)` for static/no-auth credentials
    /// (identity source: derived from the active App
    /// credentials, never from comment or wire text). `Err` means
    /// derivation was attempted and failed — callers under App
    /// identity must fail closed, not fall back to unfiltered
    /// adoption.
    fn bot_login<'a>(&'a self) -> BotLoginFuture<'a> {
        Box::pin(async { Ok(None) })
    }

    /// True when this provider mints per-installation
    /// credentials (GitHub App). The transport refuses to fall
    /// back to an unauthenticated request under such a
    /// provider: a request it cannot attribute a credential
    /// to is an error, never a silent anonymous send.
    fn is_github_app(&self) -> bool {
        false
    }

    /// Username presented to git credential prompts.
    /// PAT chain: `Some("token")`; App providers:
    /// `Some("x-access-token")`.
    fn git_username(&self) -> Option<&str>;

    /// Stable, non-secret cache namespace for this credential.
    /// Required stable across restarts for the same credential so
    /// the ETag cache stays usable; must never contain the token.
    fn cache_discriminant(&self) -> &str;

    /// Rate-limit isolation key for `repo`. PAT credentials share
    /// `"pat"`; App credentials use the installation when known.
    fn rate_limit_bucket(&self, _repo: &RepositoryId) -> String {
        "anon".to_string()
    }
}

/// Today's PAT chain as a provider: one static token, repo-agnostic.
pub struct StaticTokenProvider {
    token: String,
    discriminant: String,
}

impl StaticTokenProvider {
    pub fn new(token: String) -> Self {
        // "pat:" + first 16 hex chars of sha256(token): stable per
        // token, one-way, safe to fold into cache keys.
        let digest = Sha256::digest(token.as_bytes());
        let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
        let discriminant = format!("pat:{}", &hex[..16]);
        Self {
            token,
            discriminant,
        }
    }

    /// Wrap an optionally-resolved token (the `with_config`
    /// resolution outcome) as a shared provider.
    pub fn from_optional_token(token: Option<String>) -> Option<Arc<dyn AuthProvider>> {
        token.map(|t| Arc::new(StaticTokenProvider::new(t)) as Arc<dyn AuthProvider>)
    }
}

impl fmt::Debug for StaticTokenProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StaticTokenProvider")
            .field("discriminant", &self.discriminant)
            .field("token_present", &true)
            .finish()
    }
}

impl AuthProvider for StaticTokenProvider {
    fn bearer(&self, _repo: &RepositoryId) -> Option<&str> {
        Some(&self.token)
    }

    fn git_username(&self) -> Option<&str> {
        Some("token")
    }

    fn cache_discriminant(&self) -> &str {
        &self.discriminant
    }

    fn rate_limit_bucket(&self, _repo: &RepositoryId) -> String {
        "pat".to_string()
    }
}
