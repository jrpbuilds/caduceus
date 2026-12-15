//! GitHub auth seam (Phase 0.2).
//!
//! [`AuthProvider`] abstracts how the HTTP client obtains a bearer
//! token so the Phase 3 GitHub App installation provider can slot
//! in without client rework. Phase 0 ships a single implementation,
//! [`StaticTokenProvider`], wrapping today's PAT resolution chain —
//! default-path behaviour is unchanged.

use std::fmt;
use std::sync::Arc;

use sha2::{Digest, Sha256};

use crate::review::RepositoryId;

/// Cache discriminant for unauthenticated clients.
pub const ANON_CACHE_DISCRIMINANT: &str = "anon";

/// Seam-forward GitHub auth. Implementations must never log the
/// bearer returned here.
pub trait AuthProvider: Send + Sync + fmt::Debug {
    /// Bearer credential for `repo` (installation routing lands in
    /// Phase 3). `None` = send no Authorization header.
    fn bearer(&self, repo: &RepositoryId) -> Option<&str>;

    /// Username presented to git credential prompts.
    /// PAT chain: `Some("token")`; App providers:
    /// `Some("x-access-token")` (Phase 3).
    fn git_username(&self) -> Option<&str>;

    /// Stable, non-secret cache namespace for this credential.
    /// Required stable across restarts for the same credential so
    /// the ETag cache stays usable; must never contain the token.
    fn cache_discriminant(&self) -> &str;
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
}
