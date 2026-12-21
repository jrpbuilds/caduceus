//! Repository-identity URL parsing helpers in
//! `src/github/client/client_identity.rs`. Moved verbatim out of the
//! inline `#[cfg(test)]` module in `client_core.rs` when the client
//! was split (#895).

use url::Url;

use caduceus::github::client::client_identity::{
    path_has_repos_segment, path_has_repositories_segment, repo_from_url,
};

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
