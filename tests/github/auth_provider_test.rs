//! Phase 0.2 auth seam: `AuthProvider` + `StaticTokenProvider`
//! behaviour (repo-agnostic bearer, stable non-secret cache
//! discriminant, redacted `Debug`) and the inert-client surface.
//! Wire behaviour is pinned by `github_client_test` and
//! `token_resolution_test`; this file pins provider semantics.

use caduceus::config::Config;
use caduceus::github::{
    AuthProvider, Client, HttpCache, StaticTokenProvider, ANON_CACHE_DISCRIMINANT,
};
use caduceus::review::RepositoryId;

const TOKEN: &str = "distinctive-fake-token-xyz";

fn repo(owner: &str, name: &str) -> RepositoryId {
    RepositoryId {
        owner: owner.to_string(),
        repo: name.to_string(),
    }
}

#[test]
fn bearer_ignores_repo_and_git_username_is_token() {
    let provider = StaticTokenProvider::new(TOKEN.to_string());
    assert_eq!(
        provider.bearer(&repo("octocat", "hello-world")),
        Some(TOKEN)
    );
    assert_eq!(provider.bearer(&repo("other", "elsewhere")), Some(TOKEN));
    assert_eq!(provider.git_username(), Some("token"));
}

#[test]
fn discriminant_is_stable_distinct_and_non_secret() {
    let a1 = StaticTokenProvider::new(TOKEN.to_string());
    let a2 = StaticTokenProvider::new(TOKEN.to_string());
    let b = StaticTokenProvider::new("another-token".to_string());
    assert_eq!(a1.cache_discriminant(), a2.cache_discriminant());
    assert_ne!(a1.cache_discriminant(), b.cache_discriminant());
    assert!(a1.cache_discriminant().starts_with("pat:"));
    assert!(!a1.cache_discriminant().contains(TOKEN));
}

#[test]
fn debug_never_contains_token() {
    let provider = StaticTokenProvider::new(TOKEN.to_string());
    assert!(!format!("{:?}", provider).contains(TOKEN));

    let dir = tempfile::tempdir().expect("tempdir");
    let mut cfg = Config::test_defaults(dir.path());
    cfg.github_token = Some(TOKEN.to_string());
    let cache = HttpCache::open(dir.path()).expect("cache opens");
    let client = Client::with_cache(&cfg, cache).expect("client builds");
    assert!(!format!("{:?}", client).contains(TOKEN));
    // And the provider is reachable through the client surface.
    assert_eq!(client.token(), Some(TOKEN));
    assert_eq!(client.token_for(&repo("any", "repo")), Some(TOKEN));
    assert_eq!(client.git_username(), Some("token"));
    assert!(client.cache_auth_discriminant().starts_with("pat:"));
}

#[test]
fn from_optional_token_round_trips() {
    assert!(StaticTokenProvider::from_optional_token(None).is_none());
    let provider =
        StaticTokenProvider::from_optional_token(Some(TOKEN.to_string())).expect("provider");
    assert_eq!(provider.bearer(&repo("o", "r")), Some(TOKEN));
}

#[test]
fn inert_client_has_no_auth() {
    let client = Client::new("https://api.github.com");
    assert_eq!(client.token(), None);
    assert_eq!(client.token_for(&repo("o", "r")), None);
    assert_eq!(client.git_username(), None);
    assert_eq!(client.cache_auth_discriminant(), ANON_CACHE_DISCRIMINANT);
    assert_eq!(ANON_CACHE_DISCRIMINANT, "anon");
}
