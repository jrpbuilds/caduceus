use super::*;

#[test]
fn fork_credential_identity_parses_owner_repo() {
    let identity = fork_credential_identity("forkowner/fork-repo");
    assert_eq!(identity.owner, "forkowner");
    assert_eq!(identity.repo, "fork-repo");
}

#[test]
fn fork_credential_identity_rejects_malformed() {
    for bad in ["", "noslash", "owner/", "/repo", "a/b/c", "/"] {
        let identity = fork_credential_identity(bad);
        assert_eq!(
            identity,
            RepositoryId {
                owner: String::new(),
                repo: String::new(),
            },
            "malformed head_repo {bad:?} must yield the empty identity"
        );
    }
}
