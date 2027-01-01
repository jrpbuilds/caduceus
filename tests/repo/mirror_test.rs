//! Integration tests for `repo::mirror::BareMirror`.
//!
//! Tests cover: creation, fetch, idempotency, mode 0700, and the git
//! argv guards (ref / object-id validation before any fetch).

use caduceus::config::Config;
use caduceus::error::CaduceusError;
use caduceus::repo::BareMirror;
use caduceus::review::RepositoryId;
use caduceus::worktree::GitRunner;
#[path = "../fixtures/mod.rs"]
mod fixtures;
#[path = "../fixtures/git_refs.rs"]
pub mod git_refs;

use fixtures::tempdir;
use git_refs::{init_bare_remote, init_bare_remote_with_feature, run_command, sorted_show_refs};
use std::process::Command;

#[tokio::test]
async fn mirror_creates_bare_repo_at_storage_path() {
    let root = tempdir("ensure");
    let remote_dir = root.join("remote.git");
    let _commit = init_bare_remote(&remote_dir);
    let remote_url = format!("file://{}", remote_dir.display());

    let mut cfg = Config::test_defaults(&root);
    cfg.repo_storage_root = root.join("repos");
    cfg.git_timeout_seconds = 30;
    let runner = GitRunner::new(&cfg);

    let mirror = BareMirror::ensure(
        &runner,
        &cfg,
        "test-owner",
        "test-repo",
        &remote_url,
        "main",
    )
    .await
    .expect("BareMirror::ensure");

    assert!(mirror.path.exists(), "mirror path should exist");
    assert!(
        mirror.path.join("HEAD").exists(),
        "bare repo HEAD should exist"
    );
    assert!(
        mirror.path.join("config").exists(),
        "bare repo config should exist"
    );
    assert!(mirror
        .path
        .to_string_lossy()
        .contains("repos/mirrors/test-owner/test-repo.git"));
}

#[tokio::test]
async fn mirror_is_idempotent() {
    let root = tempdir("idempotent");
    let remote_dir = root.join("remote.git");
    let _commit = init_bare_remote(&remote_dir);
    let remote_url = format!("file://{}", remote_dir.display());

    let mut cfg = Config::test_defaults(&root);
    cfg.repo_storage_root = root.join("repos");
    cfg.git_timeout_seconds = 30;
    let runner = GitRunner::new(&cfg);

    let m1 = BareMirror::ensure(&runner, &cfg, "owner", "repo", &remote_url, "main")
        .await
        .expect("first ensure");
    let m2 = BareMirror::ensure(&runner, &cfg, "owner", "repo", &remote_url, "main")
        .await
        .expect("second ensure");

    assert_eq!(m1.path, m2.path, "same path on idempotent call");
}

#[tokio::test]
async fn mirror_fetches_refs() {
    let root = tempdir("fetch");
    let remote_dir = root.join("remote.git");
    let _commit = init_bare_remote(&remote_dir);
    let remote_url = format!("file://{}", remote_dir.display());

    let mut cfg = Config::test_defaults(&root);
    cfg.repo_storage_root = root.join("repos");
    cfg.git_timeout_seconds = 30;
    let runner = GitRunner::new(&cfg);

    let mirror = BareMirror::ensure(&runner, &cfg, "fowner", "frepo", &remote_url, "main")
        .await
        .expect("ensure");

    // Verify the mirror has the remote ref
    let oid = mirror.rev_parse(&runner, "origin/main").await.unwrap();
    assert!(
        !oid.is_empty(),
        "rev-parse should return a non-empty OID, got: {oid:?}"
    );
}

#[tokio::test]
async fn mirror_mode_0700() {
    use std::os::unix::fs::PermissionsExt;

    let root = tempdir("mode");
    let remote_dir = root.join("remote.git");
    let _commit = init_bare_remote(&remote_dir);
    let remote_url = format!("file://{}", remote_dir.display());

    let mut cfg = Config::test_defaults(&root);
    cfg.repo_storage_root = root.join("repos");
    cfg.git_timeout_seconds = 30;
    let runner = GitRunner::new(&cfg);

    let mirror = BareMirror::ensure(&runner, &cfg, "mowner", "mrepo", &remote_url, "main")
        .await
        .expect("ensure");

    let meta = std::fs::metadata(&mirror.path).expect("metadata");
    let mode = meta.permissions().mode() & 0o777;
    assert_eq!(mode, 0o700, "mirror dir should be 0700, got {:03o}", mode);
}

#[tokio::test]
async fn mirror_fetches_pr_head_sha() {
    let root = tempdir("fetch-sha");
    let remote_dir = root.join("remote.git");
    let (_commit_a, commit_b) = init_bare_remote_with_feature(&remote_dir);
    let remote_url = format!("file://{}", remote_dir.display());

    let mut cfg = Config::test_defaults(&root);
    cfg.repo_storage_root = root.join("repos");
    cfg.git_timeout_seconds = 30;
    let runner = GitRunner::new(&cfg);

    let mirror = BareMirror::ensure(&runner, &cfg, "fshaowner", "fsharepo", &remote_url, "main")
        .await
        .expect("ensure");

    let refs_before = sorted_show_refs(&mirror.path);
    mirror
        .fetch_sha(&runner, &commit_b)
        .await
        .expect("fetch_sha should fetch the PR head SHA");
    let refs_after = sorted_show_refs(&mirror.path);

    assert_eq!(
        refs_before, refs_after,
        "SHA-anchored fetch must not create branch or ref artefacts"
    );
    let oid = mirror
        .rev_parse(&runner, &commit_b)
        .await
        .expect("rev_parse should resolve the fetched SHA");
    assert_eq!(oid, commit_b, "PR head SHA should be present in the mirror");
}

#[tokio::test]
async fn mirror_rejects_unavailable_sha() {
    let root = tempdir("unavailable-sha");
    let remote_dir = root.join("remote.git");
    let (_commit_a, commit_b) = init_bare_remote_with_feature(&remote_dir);
    let remote_url = format!("file://{}", remote_dir.display());

    let mut cfg = Config::test_defaults(&root);
    cfg.repo_storage_root = root.join("repos");
    cfg.git_timeout_seconds = 30;
    let runner = GitRunner::new(&cfg);

    let mirror = BareMirror::ensure(&runner, &cfg, "uowner", "urepo", &remote_url, "main")
        .await
        .expect("ensure");

    // B is NOT in the local mirror: ensure() fetched main only.
    // Simulate force-push + GC between discovery and execution: the
    // feature branch is deleted and B (unreachable, non-ancestor of
    // main) is pruned from the remote.
    run_command(Command::new("git").current_dir(&remote_dir).args([
        "update-ref",
        "-d",
        "refs/heads/feature",
    ]));
    run_command(Command::new("git").current_dir(&remote_dir).args([
        "reflog",
        "expire",
        "--expire=now",
        "--all",
    ]));
    run_command(
        Command::new("git")
            .current_dir(&remote_dir)
            .args(["gc", "--prune=now"]),
    );

    let err = mirror
        .fetch_sha(&runner, &commit_b)
        .await
        .expect_err("fetch_sha must reject an unavailable SHA");
    assert!(
        matches!(
            err,
            CaduceusError::HeadShaUnavailable { ref sha } if sha == &commit_b
        ),
        "expected HeadShaUnavailable with sha {commit_b}, got: {err:?}"
    );
}

#[tokio::test]
async fn mirror_fetch_sha_is_idempotent() {
    let root = tempdir("fetch-sha-idempotent");
    let remote_dir = root.join("remote.git");
    let (_commit_a, commit_b) = init_bare_remote_with_feature(&remote_dir);
    let remote_url = format!("file://{}", remote_dir.display());

    let mut cfg = Config::test_defaults(&root);
    cfg.repo_storage_root = root.join("repos");
    cfg.git_timeout_seconds = 30;
    let runner = GitRunner::new(&cfg);

    let mirror = BareMirror::ensure(&runner, &cfg, "iowner", "irepo", &remote_url, "main")
        .await
        .expect("ensure");

    mirror
        .fetch_sha(&runner, &commit_b)
        .await
        .expect("first fetch_sha");
    mirror
        .fetch_sha(&runner, &commit_b)
        .await
        .expect("second fetch_sha should be a safe no-op");

    let oid = mirror
        .rev_parse(&runner, &commit_b)
        .await
        .expect("rev_parse should resolve the fetched SHA");
    assert_eq!(oid, commit_b, "PR head SHA should still be present");
}

#[test]
fn parse_diff_names_output_known_statuses_not_degraded() {
    use caduceus::repo::mirror::{parse_diff_names_output, DiffListingDegradation};
    let (names, degradation) = parse_diff_names_output(
        b"M\0src/a.rs\0A\0src/b.rs\0R100\0src/old.rs\0src/new.rs\0",
        false,
    );
    assert_eq!(degradation, DiffListingDegradation::None);
    assert_eq!(names.len(), 3);
    assert_eq!(names[0].status, 'M');
    assert_eq!(names[0].path, "src/a.rs");
    assert_eq!(names[2].status, 'R');
    assert_eq!(names[2].path, "src/new.rs");
    assert_eq!(names[2].orig_path.as_deref(), Some("src/old.rs"));
}

#[test]
fn parse_diff_names_output_unknown_status_degrades_at_prefix() {
    // C11: an unknown status letter stops the parse degraded —
    // prefix names survive, the unknown entry and everything
    // after it are dropped (prep records its placeholder).
    use caduceus::repo::mirror::{parse_diff_names_output, DiffListingDegradation};
    let (names, degradation) =
        parse_diff_names_output(b"M\0src/a.rs\0X\0src/x.rs\0A\0src/b.rs\0", false);
    assert_eq!(
        degradation,
        DiffListingDegradation::UnknownStatus,
        "unknown status letter must degrade the listing as unknown-status"
    );
    assert_eq!(names.len(), 1, "only the pre-unknown prefix survives");
    assert_eq!(names[0].path, "src/a.rs");
}

#[test]
fn parse_diff_names_output_truncation_drops_partial_tail() {
    use caduceus::repo::mirror::{parse_diff_names_output, DiffListingDegradation};
    let (names, degradation) = parse_diff_names_output(b"M\0src/a.rs\0A\0src/par", true);
    assert_eq!(degradation, DiffListingDegradation::TruncatedAtByteCap);
    assert_eq!(names.len(), 1, "partial tail record dropped, not minted");
    assert_eq!(names[0].path, "src/a.rs");
}

// Git argv hygiene

/// `git fetch` keeps parsing options after the repository
/// positional, so a base ref that begins with `-` would reach the
/// option parser. The validator is the first guard; these pin the
/// shapes it refuses and the names GitHub actually issues.
#[test]
fn ref_validator_rejects_option_and_refspec_shapes() {
    use caduceus::review::ref_rejection_reason as reject;
    for bad in [
        "",
        "-u",
        "--upload-pack=evil",
        "--exec=foo",
        "a..b",
        "a@{u",
        "@",
        "a\\b",
        "x/",
        "x.",
        "x.lock",
        "refs/heads/x.lock",
        "a b",
        "a\nb",
        "a:b",
        "a?b",
        "a*b",
        "a[b",
        "a~b",
        "a^b",
        "refs/heads/.hidden",
        "a//b",
        "/leading",
    ] {
        assert!(reject(bad).is_some(), "{bad:?} must be rejected");
    }
    for good in [
        "main",
        "master",
        "release/3.0",
        "feature/a-b_c",
        "feat/foo_bar",
        "v1.2.3",
        "dependabot/cargo/serde-1.0",
        "refs/heads/main",
    ] {
        assert_eq!(reject(good), None, "{good:?} must be accepted");
    }
}

#[test]
fn sha_validator_accepts_only_full_hex_object_ids() {
    use caduceus::review::sha_rejection_reason as reject;
    for good in [
        "0".repeat(40),
        "deadBEEFdeadbeefdeadbeefdeadbeefdeadbeef".to_string(),
        "a".repeat(64),
    ] {
        assert_eq!(reject(&good), None, "{good} must be accepted");
    }
    for bad in [
        "".to_string(),
        "abc".to_string(),
        "abc123".to_string(),
        "abcxyz".to_string(),
        "--exec=foo".to_string(),
        "-u".to_string(),
        "z".repeat(40),
        "a".repeat(39),
        "a".repeat(41),
        format!("{} ", "0".repeat(64)),
    ] {
        assert!(reject(&bad).is_some(), "{bad:?} must be rejected");
    }
}

#[test]
fn review_target_rejects_option_shaped_base_ref() {
    use caduceus::review::{validate_review_target, RepositoryId, ReviewTarget};
    let mut target = ReviewTarget {
        repository: RepositoryId {
            owner: "o".to_string(),
            repo: "r".to_string(),
        },
        pull_request: 1,
        head_sha: "a".repeat(40),
        base_sha: "b".repeat(40),
        base_ref: "--upload-pack=evil".to_string(),
        merge_base: "b".repeat(40),
    };
    let err = validate_review_target(&target).expect_err("option-shaped base_ref must fail");
    assert!(matches!(err, CaduceusError::Config(_)), "got: {err:?}");
    target.base_ref = "release/3.0".to_string();
    validate_review_target(&target).expect("valid base_ref passes");
}

#[tokio::test]
async fn mirror_ensure_rejects_option_shaped_base_branch() {
    let root = tempdir("ensure-option-branch");
    let remote_dir = root.join("remote.git");
    let _commit = init_bare_remote(&remote_dir);
    let remote_url = format!("file://{}", remote_dir.display());

    let mut cfg = Config::test_defaults(&root);
    cfg.repo_storage_root = root.join("repos");
    cfg.git_timeout_seconds = 30;
    let runner = GitRunner::new(&cfg);

    for bad in ["--upload-pack=evil", "-u", "main..evil", "main@{u"] {
        let err = BareMirror::ensure(&runner, &cfg, "argvowner", "argvrepo", &remote_url, bad)
            .await
            .expect_err("option-shaped base branch must be rejected");
        let text = format!("{err:?}");
        assert!(
            matches!(
                &err,
                CaduceusError::Git {
                    operation: "mirror-fetch",
                    ..
                }
            ) && text.contains("rejected"),
            "must be rejected before git runs, got: {text}"
        );
    }
    // No fetch happened, so the mirror holds no remote-tracking refs.
    let mirror_dir = cfg
        .repo_storage_root
        .join("mirrors")
        .join("argvowner")
        .join("argvrepo.git");
    let mirror = BareMirror::new(
        mirror_dir,
        remote_url.clone(),
        RepositoryId {
            owner: "argvowner".to_string(),
            repo: "argvrepo".to_string(),
        },
    );
    assert!(
        mirror.rev_parse(&runner, "origin/main").await.is_err(),
        "a rejected base branch must not fetch anything"
    );
}

#[tokio::test]
async fn mirror_fetch_rejects_option_shaped_base_branch() {
    let root = tempdir("fetch-option-branch");
    let remote_dir = root.join("remote.git");
    let _commit = init_bare_remote(&remote_dir);
    let remote_url = format!("file://{}", remote_dir.display());

    let mut cfg = Config::test_defaults(&root);
    cfg.repo_storage_root = root.join("repos");
    cfg.git_timeout_seconds = 30;
    let runner = GitRunner::new(&cfg);

    let mirror = BareMirror::ensure(
        &runner,
        &cfg,
        "argvfowner",
        "argvfrepo",
        &remote_url,
        "main",
    )
    .await
    .expect("ensure");
    let refs_before = sorted_show_refs(&mirror.path);
    assert!(!refs_before.is_empty(), "fixture must have fetched main");

    for bad in ["--upload-pack=evil", "-u"] {
        let err = mirror
            .fetch(&runner, bad)
            .await
            .expect_err("option-shaped base branch must be rejected");
        let text = format!("{err:?}");
        assert!(
            matches!(
                &err,
                CaduceusError::Git {
                    operation: "mirror-fetch",
                    ..
                }
            ) && text.contains("rejected"),
            "must be rejected before git runs, got: {text}"
        );
    }
    assert_eq!(
        sorted_show_refs(&mirror.path),
        refs_before,
        "rejected fetches must leave the refs untouched"
    );
}

#[tokio::test]
async fn mirror_fetch_sha_rejects_non_hex_sha() {
    let root = tempdir("fetch-sha-non-hex");
    let remote_dir = root.join("remote.git");
    let _commit = init_bare_remote(&remote_dir);
    let remote_url = format!("file://{}", remote_dir.display());

    let mut cfg = Config::test_defaults(&root);
    cfg.repo_storage_root = root.join("repos");
    cfg.git_timeout_seconds = 30;
    let runner = GitRunner::new(&cfg);

    let mirror = BareMirror::ensure(&runner, &cfg, "nhowner", "nhrepo", &remote_url, "main")
        .await
        .expect("ensure");

    for bad in ["--exec=foo", "abcxyz", "abc123", ""] {
        let err = mirror
            .fetch_sha(&runner, bad)
            .await
            .expect_err("malformed SHA must be rejected");
        let text = format!("{err:?}");
        assert!(
            matches!(
                &err,
                CaduceusError::Git {
                    operation: "mirror-fetch-sha",
                    ..
                }
            ) && text.contains("rejected"),
            "a malformed SHA never reaches git, got: {text}"
        );
    }
    // A well-formed but unknown SHA still reaches git and keeps the
    // structured unavailable-SHA contract.
    let ghost = "1111111111111111111111111111111111111111";
    let err = mirror
        .fetch_sha(&runner, ghost)
        .await
        .expect_err("unknown SHA must be unavailable");
    assert!(
        matches!(err, CaduceusError::HeadShaUnavailable { ref sha } if sha == ghost),
        "got: {err:?}"
    );
}

#[tokio::test]
async fn mirror_fetch_accepts_slashed_base_branch_behind_separator() {
    // `release/3.0` is a legitimate branch name; the `--` separator
    // must not stop git from resolving it as a refspec.
    let root = tempdir("fetch-slashed-branch");
    let remote_dir = root.join("remote.git");
    let commit = init_bare_remote(&remote_dir);
    run_command(Command::new("git").current_dir(&remote_dir).args([
        "update-ref",
        "refs/heads/release/3.0",
        &commit,
    ]));
    let remote_url = format!("file://{}", remote_dir.display());

    let mut cfg = Config::test_defaults(&root);
    cfg.repo_storage_root = root.join("repos");
    cfg.git_timeout_seconds = 30;
    let runner = GitRunner::new(&cfg);

    let mirror = BareMirror::ensure(
        &runner,
        &cfg,
        "slashedowner",
        "slashedrepo",
        &remote_url,
        "release/3.0",
    )
    .await
    .expect("ensure with a slashed base branch");
    let oid = mirror
        .rev_parse(&runner, "origin/release/3.0")
        .await
        .expect("slashed branch must be fetched as a remote-tracking ref");
    assert_eq!(oid, commit);
    // A full hex object id is also accepted by rev_parse; a
    // ref-shaped option is not.
    let by_sha = mirror
        .rev_parse(&runner, &commit)
        .await
        .expect("rev_parse by full sha");
    assert_eq!(by_sha, commit);
    let err = mirror
        .rev_parse(&runner, "--upload-pack=evil")
        .await
        .expect_err("option-shaped rev must be rejected");
    assert!(
        matches!(
            &err,
            CaduceusError::Git {
                operation: "mirror-rev-parse",
                ..
            }
        ),
        "got: {err:?}"
    );
}

// split_multi_file_diff: pure-function pins for the batched diff splitter.

#[test]
fn split_multi_file_diff_standard_and_empty_inputs() {
    use caduceus::repo::mirror::split_multi_file_diff;
    // Empty input yields an empty map.
    let empty = split_multi_file_diff(b"", &["a.txt"]);
    assert_eq!(empty.unwrap().len(), 0);

    // Two files, each with one section.
    let stdout = b"diff --git a/a.txt b/a.txt\n--- a/a.txt\n+++ b/a.txt\n@@ -1 +1 @@\n-old\n+new\ndiff --git a/b.txt b/b.txt\n--- a/b.txt\n+++ b/b.txt\n@@ -1 +1 @@\n-foo\n+bar\n";
    let map = split_multi_file_diff(stdout, &["a.txt", "b.txt"]).unwrap();
    assert_eq!(map.len(), 2);
    let a = &map["a.txt"];
    assert!(a.starts_with(b"diff --git a/a.txt b/a.txt\n"));
    assert!(a.ends_with(b"+new\n"));
    // Exactly one section header in this file's body (properly split).
    let header_count = a.windows(11).filter(|w| *w == b"diff --git ").count();
    assert_eq!(
        header_count,
        1,
        "a.txt body: {:?}",
        String::from_utf8_lossy(a)
    );
    let b = &map["b.txt"];
    assert!(b.starts_with(b"diff --git a/b.txt b/b.txt\n"));
    assert!(b.ends_with(b"+bar\n"));

    // Unchanged path (no section) is absent from the map.
    let stdout_one =
        b"diff --git a/a.txt b/a.txt\n--- a/a.txt\n+++ b/a.txt\n@@ -1 +1 @@\n-old\n+new\n";
    let map_one = split_multi_file_diff(stdout_one, &["a.txt", "unchanged.txt"]).unwrap();
    assert_eq!(map_one.len(), 1);
    assert!(!map_one.contains_key("unchanged.txt"));
}

#[test]
fn split_multi_file_diff_concatenates_typechange_sections() {
    use caduceus::repo::mirror::split_multi_file_diff;
    // A typechange (T) can emit two consecutive sections for the
    // same path; they must concatenate under one key.
    let stdout = b"diff --git a/f.txt b/f.txt\nold mode 100644\nnew mode 120000\ndiff --git a/f.txt b/f.txt\n--- a/f.txt\n+++ b/f.txt\n@@ -1 +1 @@\n-old\n+new\n";
    let map = split_multi_file_diff(stdout, &["f.txt"]).unwrap();
    assert_eq!(map.len(), 1);
    let body = &map["f.txt"];
    // Both sections present, concatenated in order.
    let first = body.windows(11).filter(|w| *w == b"diff --git ").count();
    assert_eq!(first, 2, "body: {:?}", String::from_utf8_lossy(body));
    assert!(body.starts_with(b"diff --git a/f.txt b/f.txt\nold mode"));
    assert!(body.ends_with(b"+new\n"));
}

#[test]
fn split_multi_file_diff_handles_spaced_ambiguous_and_quoted_paths() {
    use caduceus::repo::mirror::split_multi_file_diff;

    // Spaced path (unquoted header, path contains a space).
    let stdout = b"diff --git a/dir with space/f.txt b/dir with space/f.txt\n--- a/dir with space/f.txt\n+++ b/dir with space/f.txt\n@@ -1 +1 @@\n-x\n+y\n";
    let map = split_multi_file_diff(stdout, &["dir with space/f.txt"]).unwrap();
    assert!(map.contains_key("dir with space/f.txt"));

    // C-quoted path with a tab character (git quotes non-printable).
    let stdout = b"diff --git \"a/tab\\tname.txt\" \"b/tab\\tname.txt\"\n--- \"a/tab\\tname.txt\"\n+++ \"b/tab\\tname.txt\"\n@@ -1 +1 @@\n-x\n+y\n";
    let map = split_multi_file_diff(stdout, &["tab\tname.txt"]).unwrap();
    assert!(
        map.contains_key("tab\tname.txt"),
        "map keys: {:?}",
        map.keys()
    );

    // C-quoted path with an octal escape (newline = \n = \012).
    let stdout = b"diff --git \"a/new\\012line.txt\" \"b/new\\012line.txt\"\n@@ -1 +1 @@\n-x\n+y\n";
    let map = split_multi_file_diff(stdout, &["new\nline.txt"]).unwrap();
    assert!(
        map.contains_key("new\nline.txt"),
        "map keys: {:?}",
        map.keys()
    );

    // C-quoted path with a backslash escape.
    let stdout =
        b"diff --git \"a/back\\\\slash.txt\" \"b/back\\\\slash.txt\"\n@@ -1 +1 @@\n-x\n+y\n";
    let map = split_multi_file_diff(stdout, &["back\\slash.txt"]).unwrap();
    assert!(
        map.contains_key("back\\slash.txt"),
        "map keys: {:?}",
        map.keys()
    );

    // Non-ASCII UTF-8 path (unquoted, raw bytes pass through).
    let stdout = "diff --git a/caf\u{e9}.txt b/caf\u{e9}.txt\n@@ -1 +1 @@\n-x\n+y\n".as_bytes();
    let map = split_multi_file_diff(stdout, &["caf\u{e9}.txt"]).unwrap();
    assert!(
        map.contains_key("caf\u{e9}.txt"),
        "map keys: {:?}",
        map.keys()
    );

    // Ambiguous unquoted path containing " b/" — the header parser
    // must split at the correct midpoint, not at the embedded " b/".
    // Path is "foo b/bar.txt": header is "a/foo b/bar.txt b/foo b/bar.txt".
    let stdout = b"diff --git a/foo b/bar.txt b/foo b/bar.txt\n@@ -1 +1 @@\n-x\n+y\n";
    let map = split_multi_file_diff(stdout, &["foo b/bar.txt"]).unwrap();
    assert!(
        map.contains_key("foo b/bar.txt"),
        "map keys: {:?}",
        map.keys()
    );

    // CRLF line endings inside hunk bodies are preserved verbatim.
    // (Git header lines always use \n; CRLF appears only in hunk content.)
    let stdout = b"diff --git a/crlf.txt b/crlf.txt\n--- a/crlf.txt\n+++ b/crlf.txt\n@@ -1 +1 @@\n-old\r\n+new\r\n";
    let map = split_multi_file_diff(stdout, &["crlf.txt"]).unwrap();
    let body = &map["crlf.txt"];
    assert!(
        body.windows(2).any(|w| w == b"\r\n"),
        "CRLF must be preserved: {:?}",
        String::from_utf8_lossy(body)
    );

    // Raw non-UTF-8 bytes inside hunk bodies are preserved verbatim.
    let stdout = b"diff --git a/bin.txt b/bin.txt\n@@ -1 +1 @@\n-\xff\xfe\n+\x00\x01\n";
    let map = split_multi_file_diff(stdout, &["bin.txt"]).unwrap();
    let body = &map["bin.txt"];
    assert!(
        body.contains(&0xff) && body.contains(&0xfe) && body.contains(&0x00),
        "non-UTF-8 bytes must be preserved: {:?}",
        body
    );
}

#[test]
fn split_multi_file_diff_rejects_malformed_and_unexpected_inputs() {
    use caduceus::repo::mirror::{split_multi_file_diff, DiffSplitError};

    // Leading data before the first diff --git header.
    let err =
        split_multi_file_diff(b"garbage\ndiff --git a/a.txt b/a.txt\n", &["a.txt"]).unwrap_err();
    assert_eq!(err, DiffSplitError::LeadingData);

    // Header naming a path outside the expected set.
    let err = split_multi_file_diff(
        b"diff --git a/evil.txt b/evil.txt\n@@ -1 +1 @@\n-x\n+y\n",
        &["a.txt"],
    )
    .unwrap_err();
    assert_eq!(err, DiffSplitError::UnexpectedPath);

    // Malformed unquoted header: a/ and b/ paths differ.
    let err = split_multi_file_diff(
        b"diff --git a/a.txt b/b.txt\n@@ -1 +1 @@\n-x\n+y\n",
        &["a.txt"],
    )
    .unwrap_err();
    assert_eq!(err, DiffSplitError::InvalidHeader);

    // Malformed unquoted header: too short.
    let err = split_multi_file_diff(b"diff --git a/ b/\n", &[""]).unwrap_err();
    assert_eq!(err, DiffSplitError::InvalidHeader);

    // Malformed C-quoted header: unclosed quote.
    let err = split_multi_file_diff(b"diff --git \"a/a.txt \"b/a.txt\"\n", &["a.txt"]).unwrap_err();
    assert_eq!(err, DiffSplitError::InvalidHeader);

    // Malformed C-quoted header: bad escape.
    let err = split_multi_file_diff(b"diff --git \"a/a\\xq.txt\" \"b/a\\xq.txt\"\n", &["a.txt"])
        .unwrap_err();
    assert_eq!(err, DiffSplitError::InvalidHeader);

    // Malformed C-quoted header: a/ and b/ paths differ after decode.
    let err = split_multi_file_diff(
        b"diff --git \"a/a.txt\" \"b/b.txt\"\n@@ -1 +1 @@\n-x\n+y\n",
        &["a.txt"],
    )
    .unwrap_err();
    assert_eq!(err, DiffSplitError::InvalidHeader);

    // Malformed C-quoted header: out-of-range octal escape (\400 = 256 > 255).
    let err = split_multi_file_diff(
        b"diff --git \"a/a\\400.txt\" \"b/a\\400.txt\"\n@@ -1 +1 @@\n-x\n+y\n",
        &["a.txt"],
    )
    .unwrap_err();
    assert_eq!(err, DiffSplitError::InvalidHeader);
}
