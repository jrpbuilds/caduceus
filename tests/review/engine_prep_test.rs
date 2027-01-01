//! Prep-bundle tests: classification, skip
//! manifest, and added-line parsing.

use caduceus::review::engine::prep::{
    classify_path_skip, count_deleted_lines, is_secret_path, parse_added_lines,
    sort_changed_files_by_priority, AddedLine, ChangedFile, PrepBundle, SkipReason, SkippedFile,
};
use caduceus::review::{RepositoryId, ReviewTarget};
#[path = "../fixtures/mod.rs"]
mod fixtures;
#[path = "../fixtures/git_commit.rs"]
pub mod git_commit;

use fixtures::tempdir;
use git_commit::{commit_all, run_command};

#[test]
fn secret_paths_are_only_dotenv_except_example() {
    assert!(is_secret_path(".env"));
    assert!(is_secret_path("app/.env.local"));
    assert!(is_secret_path("app/.env.production"));
    assert!(!is_secret_path(".env.example"));
    assert!(!is_secret_path("app/.env.example"));
    assert!(!is_secret_path(".env.sample"));
    assert!(!is_secret_path("app/.env.template"));
    assert!(!is_secret_path("src/main.rs"));
    assert!(!is_secret_path("environment.rs"));
}

#[test]
fn secret_paths_cover_key_and_credential_files() {
    for path in [
        "id_rsa",
        "home/.ssh/id_ed25519",
        "id_ecdsa",
        "keys/id_dsa",
        "certs/server.pem",
        "tls/private.key",
        "store.p12",
        "store.pfx",
        "store.jks",
        "vault.kdbx",
        "home/.aws/credentials",
        ".aws/credentials",
        "home/.gnupg/secring.gpg",
        ".netrc",
        ".git-credentials",
        "home/.kube/config",
        ".npmrc",
        ".pypirc",
        "home/.docker/config.json",
        "gcp/service-account.json",
        "gcp/service-account-prod.json",
        "app/aws-credentials.json",
        "secrets.yaml",
        "config/secrets.yml",
        "secrets.json",
        "config/secrets.toml",
        "secret.json",
        "prod.env",
        "deploy/app.env",
        "APP.ENV",
        "terraform.tfstate",
        "infra/terraform.tfstate.backup",
        "infra/prod.tfvars",
        "keys/access.ppk",
        "vpn/client.ovpn",
        "android/release.keystore",
        "credentials",
        "config/credentials",
    ] {
        assert!(is_secret_path(path), "expected secret path: {path}");
    }
    for path in [
        "src/main.rs",
        "id_rsa.pub",
        "docs/credentials.md",
        "environment.rs",
        ".env.example",
        "app/.env.sample",
    ] {
        assert!(!is_secret_path(path), "benign path blocked: {path}");
    }
}

#[test]
fn path_classification_covers_lockfile_vendor_generated() {
    assert_eq!(classify_path_skip("Cargo.lock"), Some(SkipReason::Lockfile));
    assert_eq!(
        classify_path_skip("sub/package-lock.json"),
        Some(SkipReason::Lockfile)
    );
    assert_eq!(classify_path_skip("yarn.lock"), Some(SkipReason::Lockfile));
    assert_eq!(
        classify_path_skip("vendor/lib.rs"),
        Some(SkipReason::Vendor)
    );
    assert_eq!(
        classify_path_skip("node_modules/x/index.js"),
        Some(SkipReason::Vendor)
    );
    assert_eq!(
        classify_path_skip("target/debug/build.rs"),
        Some(SkipReason::Vendor)
    );
    assert_eq!(
        classify_path_skip("web/app.min.js"),
        Some(SkipReason::Generated)
    );
    assert_eq!(
        classify_path_skip("web/app.js.map"),
        Some(SkipReason::Generated)
    );
    assert_eq!(classify_path_skip("src/main.rs"), None);
    assert_eq!(classify_path_skip(".env"), Some(SkipReason::SecretFile));
}

#[test]
fn seed_corpus_payloads_classify_generated_boundary_exact() {
    // Byte-pinned generator output under the seed-corpus
    // fixture tree is prep-skipped as Generated so lane budget
    // lands on the generator + pins, not payload bytes. The
    // prefix is a directory boundary: near-miss siblings and
    // the generator itself stay examinable, and secret paths
    // still win first.
    assert_eq!(
        classify_path_skip("tests/eval/fixtures/seed-corpus/prep.json"),
        Some(SkipReason::Generated)
    );
    assert_eq!(
        classify_path_skip("tests/eval/fixtures/seed-corpus/nested/deep.json"),
        Some(SkipReason::Generated)
    );
    assert_eq!(
        classify_path_skip("tests/eval/fixtures/seed-corpus/.env"),
        Some(SkipReason::SecretFile)
    );
    assert_eq!(
        classify_path_skip("tests/eval/fixtures/seed-corpus2/prep.json"),
        None
    );
    assert_eq!(classify_path_skip("tests/eval/gen_seed_corpus.py"), None);
    assert_eq!(
        classify_path_skip("tests/eval/fixtures/other/prep.json"),
        None
    );
}

#[test]
fn skip_reason_wire_names_are_stable() {
    assert_eq!(SkipReason::SecretFile.as_str(), "secret_file");
    assert_eq!(SkipReason::TooManyFiles.as_str(), "too_many_files");
}

#[test]
fn added_lines_parse_with_new_side_numbers() {
    let diff = "\
diff --git a/src/main.rs b/src/main.rs
--- a/src/main.rs
+++ b/src/main.rs
@@ -1,3 +1,5 @@ fn main() {
 context one
-removed line
+added first
 context two
+added second
\\ No newline at end of file
";
    let added = parse_added_lines(diff);
    assert_eq!(added.len(), 2, "added: {added:?}");
    assert_eq!(added[0].line, 2);
    assert_eq!(added[0].text, "added first");
    assert_eq!(added[1].line, 4);
    assert_eq!(added[1].text, "added second");
}

#[test]
fn added_lines_handle_multiple_hunks_and_empty_additions() {
    let diff = "\
@@ -10,2 +10,3 @@
 keep
+
 more
@@ -40,1 +42,2 @@
 keep2
+tail
";
    let added = parse_added_lines(diff);
    assert_eq!(added.len(), 2, "added: {added:?}");
    assert_eq!(added[0].line, 11);
    assert_eq!(added[0].text, "");
    assert_eq!(added[1].line, 43);
    assert_eq!(added[1].text, "tail");
}

#[test]
fn deleted_lines_count_hunk_deletions_only() {
    let diff = "\
diff --git a/src/main.rs b/src/main.rs
--- a/src/main.rs
+++ b/src/main.rs
@@ -1,3 +1,5 @@ fn main() {
 context one
-removed line
+added first
 context two
+added second
\\ No newline at end of file
";
    assert_eq!(count_deleted_lines(diff), 1);
    assert_eq!(parse_added_lines(diff).len(), 2);
}

#[test]
fn deleted_lines_count_multiple_hunks_and_no_hunk_diffs() {
    let diff = "\
@@ -10,2 +10,3 @@
 keep
+
-old one
@@ -40,3 +42,2 @@
-old two
-old three
 keep2
";
    assert_eq!(count_deleted_lines(diff), 3);
    // Headers-only (mode-only) and empty diffs carry no hunks.
    assert_eq!(count_deleted_lines("--- a/x\n+++ b/x\n"), 0);
    assert_eq!(count_deleted_lines(""), 0);
}

#[test]
fn reviewable_churn_sums_added_and_deleted_included_lines() {
    let diff = "\
@@ -1,2 +1,3 @@
 keep
-old
+new one
+new two
";
    let bundle = PrepBundle {
        schema_version: 1,
        target: target(),
        pr_title: String::new(),
        pr_body: String::new(),
        discussion: String::new(),
        changed_files: vec![
            ChangedFile {
                path: "src/main.rs".to_string(),
                orig_path: None,
                status: 'M',
                diff: diff.to_string(),
                added_lines: parse_added_lines(diff),
            },
            ChangedFile {
                // Deleted file: name-only in prep, contributes no churn.
                path: "src/gone.rs".to_string(),
                orig_path: None,
                status: 'D',
                diff: String::new(),
                added_lines: vec![],
            },
        ],
        skipped_files: vec![SkippedFile {
            path: "Cargo.lock".to_string(),
            reason: SkipReason::Lockfile,
            bytes: Some(10_000),
        }],
        prior_findings: vec![],
    };
    assert_eq!(bundle.reviewable_churn(), 3);
}

#[tokio::test]
async fn build_prep_classifies_and_parses_real_diff() {
    use caduceus::config::Config;
    use caduceus::repo::mirror::BareMirror;
    use caduceus::review::engine::prep::build_prep;
    use caduceus::worktree::GitRunner;

    let root = tempdir("prep-build");
    let work = root.join("work");
    std::fs::create_dir_all(&work).expect("mkdir work");
    run_command(
        std::process::Command::new("git")
            .current_dir(&work)
            .args(["init", "-q", "-b", "main"]),
    );
    std::fs::write(work.join("main.txt"), "alpha\nbeta\n").expect("write main");
    std::fs::write(work.join("Cargo.lock"), "version = 3\n").expect("write lock");
    let base = commit_all(&work, "base");
    std::fs::write(work.join("main.txt"), "alpha\nbeta\ngamma added\n").expect("rewrite main");
    std::fs::write(work.join("Cargo.lock"), "version = 4\n").expect("rewrite lock");
    std::fs::write(work.join(".env"), "API_KEY=supersecret\n").expect("write env");
    let head = commit_all(&work, "head");

    let remote = root.join("remote.git");
    run_command(std::process::Command::new("git").args([
        "clone",
        "--bare",
        "-q",
        &work.to_string_lossy(),
        &remote.to_string_lossy(),
    ]));

    let mut cfg = Config::test_defaults(&root);
    cfg.repo_storage_root = root.join("repos");
    cfg.git_timeout_seconds = 30;
    let runner = GitRunner::new(&cfg);
    let remote_url = format!("file://{}", remote.display());
    let mirror = BareMirror::ensure(
        &runner,
        &cfg,
        "test-owner",
        "test-repo",
        &remote_url,
        "main",
    )
    .await
    .expect("ensure mirror");
    mirror.fetch_sha(&runner, &head).await.expect("fetch head");

    let review_target = ReviewTarget {
        repository: RepositoryId {
            owner: "test-owner".to_string(),
            repo: "test-repo".to_string(),
        },
        pull_request: 7,
        head_sha: head.clone(),
        base_sha: base.clone(),
        base_ref: "main".to_string(),
        merge_base: base.clone(),
    };
    let bundle = build_prep(
        &mirror,
        &runner,
        &review_target,
        caduceus::review::engine::prep::PrepInputs {
            pr_title: "Title",
            pr_body: "body",
            discussion: "",
            prior_findings: vec![],
            cancel: None,
            max_changed_files: caduceus::review::engine::prep::MAX_CHANGED_FILES,
        },
    )
    .await
    .expect("build prep");

    assert_eq!(bundle.changed_files.len(), 1, "bundle: {bundle:?}");
    let changed = &bundle.changed_files[0];
    assert_eq!(changed.path, "main.txt");
    assert_eq!(changed.added_lines.len(), 1);
    assert_eq!(changed.added_lines[0].line, 3);
    assert_eq!(changed.added_lines[0].text, "gamma added");

    let reasons: Vec<(&str, SkipReason)> = bundle
        .skipped_files
        .iter()
        .map(|s| (s.path.as_str(), s.reason))
        .collect();
    assert!(
        reasons.contains(&(".env", SkipReason::SecretFile)),
        "skipped: {reasons:?}"
    );
    assert!(
        reasons.contains(&("Cargo.lock", SkipReason::Lockfile)),
        "skipped: {reasons:?}"
    );
}

fn target() -> ReviewTarget {
    ReviewTarget {
        repository: RepositoryId {
            owner: "test-owner".to_string(),
            repo: "test-repo".to_string(),
        },
        pull_request: 7,
        head_sha: "a".repeat(40),
        base_sha: "b".repeat(40),
        base_ref: "main".to_string(),
        merge_base: "c".repeat(40),
    }
}

#[test]
fn skip_manifest_lists_reason_per_file() {
    let bundle = PrepBundle {
        schema_version: 1,
        target: target(),
        pr_title: "t".to_string(),
        pr_body: String::new(),
        discussion: String::new(),
        changed_files: vec![ChangedFile {
            path: "src/main.rs".to_string(),
            orig_path: None,
            status: 'M',
            diff: String::new(),
            added_lines: vec![],
        }],
        skipped_files: vec![
            SkippedFile {
                path: ".env".to_string(),
                reason: SkipReason::SecretFile,
                bytes: Some(42),
            },
            SkippedFile {
                path: "Cargo.lock".to_string(),
                reason: SkipReason::Lockfile,
                bytes: Some(10_000),
            },
        ],
        prior_findings: vec![],
    };
    let manifest = bundle.skip_manifest();
    assert!(
        manifest.contains("- .env (secret_file)"),
        "manifest: {manifest}"
    );
    assert!(
        manifest.contains("- Cargo.lock (lockfile)"),
        "manifest: {manifest}"
    );
}

#[test]
fn prep_bundle_round_trips_through_serde() {
    // B5: the bundle is a replayable snapshot (`SkippedFile.bytes`
    // is `Option<usize>`: unknown size is `None`).
    let bundle = PrepBundle {
        schema_version: caduceus::review::engine::prep::PREP_BUNDLE_SCHEMA_VERSION,
        target: target(),
        pr_title: "Title".to_string(),
        pr_body: "body".to_string(),
        discussion: "note".to_string(),
        changed_files: vec![ChangedFile {
            path: "src/main.rs".to_string(),
            orig_path: None,
            status: 'M',
            diff: "@@ -1 +1 @@\n+x\n".to_string(),
            added_lines: vec![caduceus::review::engine::prep::AddedLine {
                line: 1,
                text: "x".to_string(),
            }],
        }],
        skipped_files: vec![SkippedFile {
            path: ".env".to_string(),
            reason: SkipReason::SecretFile,
            bytes: None,
        }],
        prior_findings: vec![],
    };
    let json = serde_json::to_string(&bundle).expect("serialize bundle");
    let back: PrepBundle = serde_json::from_str(&json).expect("deserialize bundle");
    assert_eq!(back, bundle);
    assert_eq!(back.schema_version, 1);
}

/// B2 degraded-completion: an oversized single-file diff is
/// classified and skipped (bounded read), never an OOM/error.
#[tokio::test]
async fn build_prep_skips_oversized_diff_and_completes() {
    use caduceus::config::Config;
    use caduceus::repo::mirror::BareMirror;
    use caduceus::review::engine::prep::build_prep;
    use caduceus::worktree::GitRunner;

    let root = tempdir("prep-oversized");
    let work = root.join("work");
    std::fs::create_dir_all(&work).expect("mkdir work");
    run_command(
        std::process::Command::new("git")
            .current_dir(&work)
            .args(["init", "-q", "-b", "main"]),
    );
    std::fs::write(work.join("big.txt"), "seed\n").expect("write seed");
    let base = commit_all(&work, "base");
    let mut big = String::from("seed\n");
    for i in 0..12_000 {
        big.push_str(&format!("added line {i} with some padding padding\n"));
    }
    std::fs::write(work.join("big.txt"), &big).expect("write big");
    let head = commit_all(&work, "head");

    let remote = root.join("remote.git");
    run_command(std::process::Command::new("git").args([
        "clone",
        "--bare",
        "-q",
        &work.to_string_lossy(),
        &remote.to_string_lossy(),
    ]));
    let mut cfg = Config::test_defaults(&root);
    cfg.repo_storage_root = root.join("repos");
    cfg.git_timeout_seconds = 30;
    let runner = GitRunner::new(&cfg);
    let remote_url = format!("file://{}", remote.display());
    let mirror = BareMirror::ensure(
        &runner,
        &cfg,
        "test-owner",
        "test-repo",
        &remote_url,
        "main",
    )
    .await
    .expect("ensure mirror");
    mirror.fetch_sha(&runner, &head).await.expect("fetch head");
    let target = ReviewTarget {
        repository: RepositoryId {
            owner: "test-owner".to_string(),
            repo: "test-repo".to_string(),
        },
        pull_request: 7,
        head_sha: head,
        base_sha: base.clone(),
        base_ref: "main".to_string(),
        merge_base: base,
    };
    let bundle = build_prep(
        &mirror,
        &runner,
        &target,
        caduceus::review::engine::prep::PrepInputs {
            pr_title: "Big",
            pr_body: "",
            discussion: "",
            prior_findings: vec![],
            cancel: None,
            max_changed_files: caduceus::review::engine::prep::MAX_CHANGED_FILES,
        },
    )
    .await
    .expect("prep completes degraded");
    assert!(bundle.changed_files.is_empty());
    assert!(
        bundle
            .skipped_files
            .iter()
            .any(|s| s.reason == SkipReason::OversizedDiff),
        "manifest: {:?}",
        bundle.skipped_files
    );
}

/// A fixture-heavy PR shape (generator source + pins
/// plus churn-heavy seed-corpus payloads) keeps the generator
/// and pins examinable: payloads are prep-skipped as Generated
/// and contribute no churn to the reviewable set, so bucket
/// selection (changed_files.len() + reviewable_churn) sizes
/// the run from the source surface, not fixture bytes.
#[tokio::test]
async fn build_prep_skips_seed_corpus_payloads_examines_generator() {
    use caduceus::config::Config;
    use caduceus::repo::mirror::BareMirror;
    use caduceus::review::engine::prep::build_prep;
    use caduceus::worktree::GitRunner;

    let root = tempdir("prep-seed-corpus");
    let work = root.join("work");
    let corpus_dir = work.join("tests/eval/fixtures/seed-corpus");
    let eval_dir = work.join("tests/eval");
    std::fs::create_dir_all(&corpus_dir).expect("mkdir corpus");
    run_command(
        std::process::Command::new("git")
            .current_dir(&work)
            .args(["init", "-q", "-b", "main"]),
    );
    std::fs::write(
        eval_dir.join("gen_seed_corpus.py"),
        "# generator v1\nprint('seed')\n",
    )
    .expect("write generator");
    std::fs::write(corpus_dir.join("prep.json"), "{\"seed\":1}\n").expect("write payload");
    let base = commit_all(&work, "base");

    std::fs::write(
        eval_dir.join("gen_seed_corpus.py"),
        "# generator v2\nprint('seed')\nprint('respin')\n",
    )
    .expect("rewrite generator");
    std::fs::write(eval_dir.join("pin.txt"), "frozen pin\n").expect("write pin");
    let mut payload = String::from("{\"seed\":2}\n");
    for i in 0..500 {
        payload.push_str(&format!("\"line\": {i},\n"));
    }
    std::fs::write(corpus_dir.join("prep.json"), &payload).expect("rewrite payload");
    let head = commit_all(&work, "head");

    let remote = root.join("remote.git");
    run_command(std::process::Command::new("git").args([
        "clone",
        "--bare",
        "-q",
        &work.to_string_lossy(),
        &remote.to_string_lossy(),
    ]));

    let mut cfg = Config::test_defaults(&root);
    cfg.repo_storage_root = root.join("repos");
    cfg.git_timeout_seconds = 30;
    let runner = GitRunner::new(&cfg);
    let remote_url = format!("file://{}", remote.display());
    let mirror = BareMirror::ensure(
        &runner,
        &cfg,
        "test-owner",
        "test-repo",
        &remote_url,
        "main",
    )
    .await
    .expect("ensure mirror");
    mirror.fetch_sha(&runner, &head).await.expect("fetch head");
    let target = ReviewTarget {
        repository: RepositoryId {
            owner: "test-owner".to_string(),
            repo: "test-repo".to_string(),
        },
        pull_request: 7,
        head_sha: head,
        base_sha: base.clone(),
        base_ref: "main".to_string(),
        merge_base: base,
    };
    let bundle = build_prep(
        &mirror,
        &runner,
        &target,
        caduceus::review::engine::prep::PrepInputs {
            pr_title: "Fixture-heavy",
            pr_body: "",
            discussion: "",
            prior_findings: vec![],
            cancel: None,
            max_changed_files: caduceus::review::engine::prep::MAX_CHANGED_FILES,
        },
    )
    .await
    .expect("build prep");
    let mut changed: Vec<&str> = bundle
        .changed_files
        .iter()
        .map(|f| f.path.as_str())
        .collect();
    changed.sort();
    assert_eq!(
        changed,
        vec!["tests/eval/gen_seed_corpus.py", "tests/eval/pin.txt"],
        "generator + pin examinable, payload excluded"
    );
    assert!(
        bundle.skipped_files.iter().any(|s| {
            s.path == "tests/eval/fixtures/seed-corpus/prep.json"
                && s.reason == SkipReason::Generated
        }),
        "payload skipped as Generated: {:?}",
        bundle.skipped_files
    );
    // Churn: generator (1 del + 2 add) + pin (1 add) = 4; the
    // 500-line payload rewrite contributes nothing.
    assert_eq!(bundle.reviewable_churn(), 4);
}

/// B2 degraded-completion: more changed files than the prep cap
/// completes with a too_many_files manifest instead of loading
/// every diff.
#[tokio::test]
async fn build_prep_many_files_completes_with_manifest() {
    use caduceus::config::Config;
    use caduceus::repo::mirror::BareMirror;
    use caduceus::review::engine::prep::build_prep;
    use caduceus::worktree::GitRunner;

    let root = tempdir("prep-many");
    let work = root.join("work");
    std::fs::create_dir_all(&work).expect("mkdir work");
    run_command(
        std::process::Command::new("git")
            .current_dir(&work)
            .args(["init", "-q", "-b", "main"]),
    );
    std::fs::write(work.join("seed.txt"), "seed\n").expect("write seed");
    let base = commit_all(&work, "base");
    let cap = caduceus::review::engine::prep::MAX_CHANGED_FILES;
    let over = 50;
    for i in 0..(cap + over) {
        std::fs::write(work.join(format!("f{i:03}.txt")), "x\n").expect("write file");
    }
    let head = commit_all(&work, "head");

    let remote = root.join("remote.git");
    run_command(std::process::Command::new("git").args([
        "clone",
        "--bare",
        "-q",
        &work.to_string_lossy(),
        &remote.to_string_lossy(),
    ]));
    let mut cfg = Config::test_defaults(&root);
    cfg.repo_storage_root = root.join("repos");
    cfg.git_timeout_seconds = 30;
    let runner = GitRunner::new(&cfg);
    let remote_url = format!("file://{}", remote.display());
    let mirror = BareMirror::ensure(
        &runner,
        &cfg,
        "test-owner",
        "test-repo",
        &remote_url,
        "main",
    )
    .await
    .expect("ensure mirror");
    mirror.fetch_sha(&runner, &head).await.expect("fetch head");
    let target = ReviewTarget {
        repository: RepositoryId {
            owner: "test-owner".to_string(),
            repo: "test-repo".to_string(),
        },
        pull_request: 7,
        head_sha: head,
        base_sha: base.clone(),
        base_ref: "main".to_string(),
        merge_base: base,
    };
    let bundle = build_prep(
        &mirror,
        &runner,
        &target,
        caduceus::review::engine::prep::PrepInputs {
            pr_title: "Many",
            pr_body: "",
            discussion: "",
            prior_findings: vec![],
            cancel: None,
            max_changed_files: cap,
        },
    )
    .await
    .expect("prep completes with manifest");
    assert_eq!(bundle.changed_files.len(), cap);
    assert_eq!(bundle.skipped_files.len(), over);
    assert!(bundle
        .skipped_files
        .iter()
        .all(|s| s.reason == SkipReason::TooManyFiles));
}

/// M8 regressions, real git:
/// - `.env` renamed to a clean name with edits is still a
///   secret skip (orig path checked);
/// - an oversized lockfile reports `lockfile`, not oversized;
/// - removing a generated-marker line does not skip the file.
#[tokio::test]
async fn build_prep_rename_from_secret_and_reason_order() {
    use caduceus::config::Config;
    use caduceus::repo::mirror::BareMirror;
    use caduceus::review::engine::prep::build_prep;
    use caduceus::worktree::GitRunner;

    let root = tempdir("prep-m8");
    let work = root.join("work");
    std::fs::create_dir_all(&work).expect("mkdir work");
    run_command(
        std::process::Command::new("git")
            .current_dir(&work)
            .args(["init", "-q", "-b", "main"]),
    );
    // Many shared lines so git detects the rename below
    // (similarity threshold), exercising the orig-path check.
    let env_body: String = (0..20).map(|i| format!("KEY_{i}=value{i}\n")).collect();
    std::fs::write(work.join(".env"), &env_body).expect("write env");
    std::fs::write(work.join("Cargo.lock"), "version = 3\n").expect("write lock");
    std::fs::write(
        work.join("gen.rs"),
        "// Code generated by x. DO NOT EDIT.\nfn a() {}\n",
    )
    .expect("write gen");
    let base = commit_all(&work, "base");

    // Rename .env -> visible.txt with an edit (secret diff under
    // a clean name if orig is not checked).
    run_command(std::process::Command::new("git").current_dir(&work).args([
        "mv",
        ".env",
        "visible.txt",
    ]));
    let mut edited = env_body.clone();
    edited.push_str("EXTRA=rotated\n");
    std::fs::write(work.join("visible.txt"), &edited).expect("edit renamed");
    // Oversized lockfile change.
    let mut lock = String::from("version = 4\n");
    for i in 0..9000 {
        lock.push_str(&format!("[[package]] name = \"p{i}\" padding padding\n"));
    }
    std::fs::write(work.join("Cargo.lock"), &lock).expect("write big lock");
    // Remove the generated marker (file must NOT be skipped).
    std::fs::write(work.join("gen.rs"), "fn a() {}\nfn b() {}\n").expect("rewrite gen");
    // Marker as the FIRST added line: generated skip applies.
    std::fs::write(
        work.join("early.rs"),
        "// Code generated by x. DO NOT EDIT.\nfn e() {}\n",
    )
    .expect("write early");
    // Marker deep in the added lines (spec: diff head only):
    // hand-written file mentioning codegen must NOT be skipped.
    let mut deep = String::new();
    for i in 0..40 {
        deep.push_str(&format!("fn d{i}() {{}}\n"));
    }
    deep.push_str("// Code generated by x. DO NOT EDIT.\n");
    std::fs::write(work.join("deep.rs"), deep).expect("write deep");
    let head = commit_all(&work, "head");

    let remote = root.join("remote.git");
    run_command(std::process::Command::new("git").args([
        "clone",
        "--bare",
        "-q",
        &work.to_string_lossy(),
        &remote.to_string_lossy(),
    ]));
    let mut cfg = Config::test_defaults(&root);
    cfg.repo_storage_root = root.join("repos");
    cfg.git_timeout_seconds = 30;
    let runner = GitRunner::new(&cfg);
    let remote_url = format!("file://{}", remote.display());
    let mirror = BareMirror::ensure(
        &runner,
        &cfg,
        "test-owner",
        "test-repo",
        &remote_url,
        "main",
    )
    .await
    .expect("ensure mirror");
    mirror.fetch_sha(&runner, &head).await.expect("fetch head");
    let target = ReviewTarget {
        repository: RepositoryId {
            owner: "test-owner".to_string(),
            repo: "test-repo".to_string(),
        },
        pull_request: 7,
        head_sha: head,
        base_sha: base.clone(),
        base_ref: "main".to_string(),
        merge_base: base,
    };
    let bundle = build_prep(
        &mirror,
        &runner,
        &target,
        caduceus::review::engine::prep::PrepInputs {
            pr_title: "M8",
            pr_body: "",
            discussion: "",
            prior_findings: vec![],
            cancel: None,
            max_changed_files: caduceus::review::engine::prep::MAX_CHANGED_FILES,
        },
    )
    .await
    .expect("build prep");

    let skipped: Vec<(&str, SkipReason)> = bundle
        .skipped_files
        .iter()
        .map(|s| (s.path.as_str(), s.reason))
        .collect();
    assert!(
        skipped.contains(&("visible.txt", SkipReason::SecretFile)),
        "rename-from-secret must skip as secret: {skipped:?} changed={:?}",
        bundle
            .changed_files
            .iter()
            .map(|f| &f.path)
            .collect::<Vec<_>>()
    );
    assert!(
        skipped.contains(&("Cargo.lock", SkipReason::Lockfile)),
        "oversized lockfile reports lockfile: {skipped:?}"
    );
    assert!(
        bundle.changed_files.iter().any(|f| f.path == "gen.rs"),
        "marker removal must not skip gen.rs: skipped={skipped:?}"
    );
    assert!(
        skipped.contains(&("early.rs", SkipReason::Generated)),
        "marker in first added lines skips as generated: {skipped:?}"
    );
    assert!(
        bundle.changed_files.iter().any(|f| f.path == "deep.rs"),
        "marker beyond the diff-head window must not skip deep.rs: skipped={skipped:?}"
    );
}

// ---------------------------------------------------------------------------
// Gate-hardening additions: serialized-bundle leakage scan, strict loader pin,
// placeholder survival, deleted/mode-only handling, manifest cap.
// ---------------------------------------------------------------------------

#[test]
fn secret_paths_are_case_insensitive() {
    assert!(is_secret_path(".ENV"));
    assert!(is_secret_path("app/.Env.Local"));
    assert!(is_secret_path("app/.ENVRC"));
    assert!(!is_secret_path("app/.ENV.EXAMPLE"));
    assert!(!is_secret_path("src/environment.ts"));
    // N5: prefix semantics are fail-closed for dotfile variants.
    assert!(is_secret_path("src/.environment.ts"));
    assert!(is_secret_path(".env_old"));
    assert!(is_secret_path(".env-backup"));
}

fn load_strict(json: &str) -> Result<PrepBundle, String> {
    // Harness discipline: the live PrepBundle type is
    // lenient (forward-compatible snapshots); the eval loader
    // must reject unknown keys at every depth so a smuggled
    // `expected` block can never ride a bundle into scoring.
    // Nested objects are walked against the PrepBundle serde
    // shape, not just the top level.
    fn walk(value: &serde_json::Value, ctx: &str) -> Result<(), String> {
        let allowed: &[&str] = match ctx {
            "root" => &[
                "schema_version",
                "target",
                "pr_title",
                "pr_body",
                "discussion",
                "changed_files",
                "skipped_files",
                "prior_findings",
            ],
            "target" => &[
                "repository",
                "pull_request",
                "head_sha",
                "base_sha",
                "base_ref",
                "merge_base",
            ],
            "repository" => &["owner", "repo"],
            "changed_files" => &["path", "orig_path", "status", "diff", "added_lines"],
            "added_lines" => &["line", "text"],
            "skipped_files" => &["path", "reason", "bytes"],
            "prior_findings" => &["id", "severity", "category", "title", "path", "line"],
            _ => &[],
        };
        match value {
            serde_json::Value::Object(obj) => {
                for (key, child_value) in obj {
                    if !allowed.contains(&key.as_str()) {
                        return Err(format!("unknown key {key} in {ctx}"));
                    }
                    let child_ctx = match key.as_str() {
                        "target" | "repository" | "changed_files" | "skipped_files"
                        | "prior_findings" | "added_lines" => key.as_str(),
                        _ => ctx,
                    };
                    walk(child_value, child_ctx)?;
                }
                Ok(())
            }
            serde_json::Value::Array(items) => {
                for item in items {
                    walk(item, ctx)?;
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }
    let value: serde_json::Value = serde_json::from_str(json).map_err(|e| e.to_string())?;
    walk(&value, "root")?;
    serde_json::from_value(value).map_err(|e| e.to_string())
}

#[tokio::test]
async fn serialized_bundle_never_carries_secret_bytes_and_placeholder_survives() {
    use caduceus::config::Config;
    use caduceus::repo::mirror::BareMirror;
    use caduceus::review::engine::prep::build_prep;
    use caduceus::review::engine::static_analysis::run_static;
    use caduceus::worktree::GitRunner;

    let root = tempdir("prep-p3a");
    let work = root.join("work");
    std::fs::create_dir_all(work.join("src")).expect("mkdir");
    run_command(
        std::process::Command::new("git")
            .current_dir(&work)
            .args(["init", "-q", "-b", "main"]),
    );
    std::fs::write(work.join("main.txt"), "alpha\n").expect("main base");
    std::fs::write(work.join(".env.example"), "EXAMPLE_NOT_A_SECRET=\n").expect("example base");
    std::fs::write(work.join("src/code.rs"), "fn f() {}\n").expect("code base");
    let base = commit_all(&work, "base");
    std::fs::write(work.join("main.txt"), "alpha\ngamma\n").expect("main head");
    std::fs::write(work.join(".env"), "API_KEY=supersecret-canary\n").expect("env head");
    std::fs::write(
        work.join(".env.example"),
        "EXAMPLE_NOT_A_SECRET=placeholder\n",
    )
    .expect("example head");
    std::fs::write(
        work.join("src/code.rs"),
        "fn f() {}\nconst PLACEHOLDER: &str = \"EXAMPLE_NOT_A_SECRET\";\n",
    )
    .expect("code head");
    let head = commit_all(&work, "head");

    let remote = root.join("remote.git");
    run_command(std::process::Command::new("git").args([
        "clone",
        "--bare",
        "-q",
        &work.to_string_lossy(),
        &remote.to_string_lossy(),
    ]));
    let mut cfg = Config::test_defaults(&root);
    cfg.repo_storage_root = root.join("repos");
    cfg.git_timeout_seconds = 30;
    let runner = GitRunner::new(&cfg);
    let remote_url = format!("file://{}", remote.display());
    let mirror = BareMirror::ensure(
        &runner,
        &cfg,
        "test-owner",
        "test-repo",
        &remote_url,
        "main",
    )
    .await
    .expect("ensure mirror");
    mirror.fetch_sha(&runner, &head).await.expect("fetch head");
    let review_target = ReviewTarget {
        repository: RepositoryId {
            owner: "test-owner".to_string(),
            repo: "test-repo".to_string(),
        },
        pull_request: 7,
        head_sha: head.clone(),
        base_sha: base.clone(),
        base_ref: "main".to_string(),
        merge_base: base.clone(),
    };
    let bundle = build_prep(
        &mirror,
        &runner,
        &review_target,
        caduceus::review::engine::prep::PrepInputs {
            pr_title: "Title",
            pr_body: "body",
            discussion: "",
            prior_findings: vec![],
            cancel: None,
            max_changed_files: caduceus::review::engine::prep::MAX_CHANGED_FILES,
        },
    )
    .await
    .expect("build prep");

    // P3a gate: no secret bytes anywhere in the serialized
    // bundle, and no host filesystem paths either.
    let serialized = serde_json::to_string(&bundle).expect("serialize bundle");
    assert!(
        !serialized.contains("supersecret-canary"),
        "secret bytes leaked into serialized bundle"
    );
    assert!(
        !serialized.contains(&root.to_string_lossy().to_string()),
        "host path leaked into serialized bundle"
    );

    // Strict loader accepts the clean bundle, rejects a
    // smuggled scoring key.
    let loaded = load_strict(&serialized).expect("clean bundle loads strict");
    assert_eq!(loaded, bundle);
    let mut smuggled: serde_json::Value = serde_json::from_str(&serialized).expect("parse value");
    smuggled["expected"] = serde_json::json!({"findings": []});
    let smuggled_json = serde_json::to_string(&smuggled).expect("reserialize");
    assert!(
        load_strict(&smuggled_json).is_err(),
        "smuggled `expected` key must be rejected"
    );

    // Depth: smuggled keys nested inside bundle objects are
    // rejected too (changed_files / skipped_files proven
    // non-empty by the asserts around this block).
    let mut nested: serde_json::Value = serde_json::from_str(&serialized).expect("parse value");
    nested["changed_files"][0]["expected"] = serde_json::json!({"findings": []});
    let nested_json = serde_json::to_string(&nested).expect("reserialize");
    assert!(
        load_strict(&nested_json).is_err(),
        "smuggled key nested in changed_files must be rejected"
    );
    let mut nested_skip: serde_json::Value =
        serde_json::from_str(&serialized).expect("parse value");
    nested_skip["skipped_files"][0]["expected"] = serde_json::json!(true);
    let nested_skip_json = serde_json::to_string(&nested_skip).expect("reserialize");
    assert!(
        load_strict(&nested_skip_json).is_err(),
        "smuggled key nested in skipped_files must be rejected"
    );

    // The placeholder survives prep verbatim (it is not a
    // credential) and no static finding quotes it.
    let example = bundle
        .changed_files
        .iter()
        .find(|f| f.path == ".env.example")
        .expect(".env.example is included, not skipped");
    assert!(example.diff.contains("EXAMPLE_NOT_A_SECRET"));
    assert!(
        bundle
            .skipped_files
            .iter()
            .any(|s| s.path == ".env" && s.reason == SkipReason::SecretFile),
        ".env skipped as secret: {:?}",
        bundle.skipped_files
    );
    let report = run_static(&bundle);
    for f in &report.findings {
        for ev in &f.evidence {
            assert!(
                !ev.snippet.contains("EXAMPLE_NOT_A_SECRET"),
                "placeholder quoted by static finding {}",
                f.source_finder
            );
        }
        assert!(!f.title.contains("EXAMPLE_NOT_A_SECRET"));
        assert!(!f.body.contains("EXAMPLE_NOT_A_SECRET"));
    }
    // Empty-findings guard: the per-finding loop above passes
    // vacuously over zero findings, so the whole report is
    // checked in Debug form — the placeholder must not appear
    // in any field whether or not findings were emitted.
    let report_debug = format!("{report:?}");
    assert!(
        !report_debug.contains("EXAMPLE_NOT_A_SECRET"),
        "placeholder leaked into serialized static report"
    );
}

#[tokio::test]
async fn deleted_and_mode_only_files_carry_no_diff_text() {
    use caduceus::config::Config;
    use caduceus::repo::mirror::BareMirror;
    use caduceus::review::engine::prep::build_prep;
    use caduceus::worktree::GitRunner;

    let root = tempdir("prep-deleted-mode");
    let work = root.join("work");
    std::fs::create_dir_all(&work).expect("mkdir");
    run_command(
        std::process::Command::new("git")
            .current_dir(&work)
            .args(["init", "-q", "-b", "main"]),
    );
    std::fs::write(work.join("gone.rs"), "bye\n").expect("gone base");
    std::fs::write(work.join("script.sh"), "echo hi\n").expect("script base");
    std::fs::write(work.join("main.rs"), "fn main() {}\n").expect("main base");
    let base = commit_all(&work, "base");
    std::fs::remove_file(work.join("gone.rs")).expect("delete gone");
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = std::fs::metadata(work.join("script.sh"))
            .expect("script meta")
            .permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(work.join("script.sh"), perms).expect("chmod script");
    }
    std::fs::write(work.join("main.rs"), "fn main() { println!(\"x\"); }\n").expect("main head");
    let head = commit_all(&work, "head");

    let remote = root.join("remote.git");
    run_command(std::process::Command::new("git").args([
        "clone",
        "--bare",
        "-q",
        &work.to_string_lossy(),
        &remote.to_string_lossy(),
    ]));
    let mut cfg = Config::test_defaults(&root);
    cfg.repo_storage_root = root.join("repos");
    cfg.git_timeout_seconds = 30;
    let runner = GitRunner::new(&cfg);
    let remote_url = format!("file://{}", remote.display());
    let mirror = BareMirror::ensure(
        &runner,
        &cfg,
        "test-owner",
        "test-repo",
        &remote_url,
        "main",
    )
    .await
    .expect("ensure mirror");
    mirror.fetch_sha(&runner, &head).await.expect("fetch head");
    let review_target = ReviewTarget {
        repository: RepositoryId {
            owner: "test-owner".to_string(),
            repo: "test-repo".to_string(),
        },
        pull_request: 7,
        head_sha: head.clone(),
        base_sha: base.clone(),
        base_ref: "main".to_string(),
        merge_base: base.clone(),
    };
    let bundle = build_prep(
        &mirror,
        &runner,
        &review_target,
        caduceus::review::engine::prep::PrepInputs {
            pr_title: "Title",
            pr_body: "",
            discussion: "",
            prior_findings: vec![],
            cancel: None,
            max_changed_files: caduceus::review::engine::prep::MAX_CHANGED_FILES,
        },
    )
    .await
    .expect("build prep");

    let gone = bundle
        .changed_files
        .iter()
        .find(|f| f.path == "gone.rs")
        .expect("deletion recorded as changed file");
    assert_eq!(gone.status, 'D');
    assert!(gone.diff.is_empty(), "deleted file carries no diff text");
    assert!(gone.added_lines.is_empty());

    let script = bundle
        .changed_files
        .iter()
        .find(|f| f.path == "script.sh")
        .expect("mode-only change recorded");
    assert_eq!(script.status, 'M');
    assert!(script.diff.is_empty(), "mode-only carries no diff text");
}

#[test]
fn skip_manifest_is_byte_capped_with_omission_note() {
    let bundle = PrepBundle {
        schema_version: 1,
        target: target(),
        pr_title: String::new(),
        pr_body: String::new(),
        discussion: String::new(),
        changed_files: vec![],
        skipped_files: (0..5000)
            .map(|i| SkippedFile {
                path: format!("some/deeply/nested/path/file-{i:05}.rs"),
                reason: SkipReason::TooManyFiles,
                bytes: None,
            })
            .collect(),
        prior_findings: vec![],
    };
    let manifest = bundle.skip_manifest();
    assert!(
        manifest.len() <= caduceus::review::engine::prep::MAX_SKIP_MANIFEST_BYTES + 64,
        "manifest capped: {} bytes",
        manifest.len()
    );
    assert!(
        manifest.contains("more skipped file(s) omitted"),
        "omission note present: {}",
        &manifest[manifest.len().saturating_sub(80)..]
    );
}

#[test]
fn skip_manifest_neutralises_multibyte_prefixed_needle() {
    // Security round-3 audit (same class as sticky): the prep
    // manifest neutraliser searched a `to_lowercase()` copy and
    // sliced the original at shifted offsets. U+212A lowercases
    // 3 bytes → 1 ('k'); pre-fix this panicked mid-char.
    use caduceus::review::engine::prep::{PrepBundle, SkipReason, SkippedFile};
    let bundle = PrepBundle {
        schema_version: 1,
        target: target(),
        pr_title: "t".to_string(),
        pr_body: String::new(),
        discussion: String::new(),
        changed_files: Vec::new(),
        skipped_files: vec![SkippedFile {
            path: "src/\u{212a}</details>.rs".to_string(),
            reason: SkipReason::SecretFile,
            bytes: None,
        }],
        prior_findings: Vec::new(),
    };
    let manifest = bundle.skip_manifest();
    assert!(
        manifest.contains("\u{200b}/details>"),
        "needle broken after multibyte path prefix: {manifest}"
    );
    assert!(
        !manifest.contains("</details>"),
        "raw closer must not survive in manifest: {manifest}"
    );
}

fn priority_file(path: &str, status: char, hunk: bool, added: usize) -> ChangedFile {
    ChangedFile {
        path: path.to_string(),
        orig_path: None,
        status,
        diff: if hunk {
            "@@ -1 +1 @@\n+line\n".to_string()
        } else {
            String::new()
        },
        added_lines: (0..added)
            .map(|i| AddedLine {
                line: (i + 1) as u32,
                text: "line".to_string(),
            })
            .collect(),
    }
}

#[test]
fn priority_order_hunk_first_churn_desc_prod_before_tests_deleted_last() {
    // L2 sampling (S1): deterministic priority order — hunk-bearing
    // first, churn descending, production before tests before docs
    // at equal churn, name-only (deleted/mode-only) files last,
    // path ascending as the final tie-break.
    let mut files = vec![
        priority_file("src/mode.rs", 'M', false, 0),
        priority_file("tests/small_test.rs", 'M', true, 2),
        priority_file("docs/big.md", 'M', true, 50),
        priority_file("src/gone.rs", 'D', false, 0),
        priority_file("tests/big_test.rs", 'M', true, 50),
        priority_file("src/small.rs", 'M', true, 2),
        priority_file("src/big.rs", 'M', true, 50),
    ];
    sort_changed_files_by_priority(&mut files);
    let ordered: Vec<&str> = files.iter().map(|f| f.path.as_str()).collect();
    assert_eq!(
        ordered,
        vec![
            "src/big.rs",
            "tests/big_test.rs",
            "docs/big.md",
            "src/small.rs",
            "tests/small_test.rs",
            "src/gone.rs",
            "src/mode.rs",
        ]
    );
}

// ---- prep/mirror residual e2e pins ----

fn init_work_repo(root: &std::path::Path) -> std::path::PathBuf {
    let work = root.join("work");
    std::fs::create_dir_all(&work).expect("mkdir work");
    run_command(
        std::process::Command::new("git")
            .current_dir(&work)
            .args(["init", "-q", "-b", "main"]),
    );
    work
}

async fn prep_mirror_and_target(
    root: &std::path::Path,
    work: &std::path::Path,
    base: &str,
    head: &str,
) -> (
    caduceus::repo::mirror::BareMirror,
    caduceus::worktree::GitRunner,
    ReviewTarget,
) {
    use caduceus::config::Config;
    use caduceus::repo::mirror::BareMirror;
    use caduceus::worktree::GitRunner;

    let remote = root.join("remote.git");
    run_command(std::process::Command::new("git").args([
        "clone",
        "--bare",
        "-q",
        &work.to_string_lossy(),
        &remote.to_string_lossy(),
    ]));
    let mut cfg = Config::test_defaults(root);
    cfg.repo_storage_root = root.join("repos");
    cfg.git_timeout_seconds = 30;
    let runner = GitRunner::new(&cfg);
    let remote_url = format!("file://{}", remote.display());
    let mirror = BareMirror::ensure(
        &runner,
        &cfg,
        "test-owner",
        "test-repo",
        &remote_url,
        "main",
    )
    .await
    .expect("ensure mirror");
    mirror.fetch_sha(&runner, head).await.expect("fetch head");
    let review_target = ReviewTarget {
        repository: RepositoryId {
            owner: "test-owner".to_string(),
            repo: "test-repo".to_string(),
        },
        pull_request: 7,
        head_sha: head.to_string(),
        base_sha: base.to_string(),
        base_ref: "main".to_string(),
        merge_base: base.to_string(),
    };
    (mirror, runner, review_target)
}

async fn bundle_range(
    root: &std::path::Path,
    work: &std::path::Path,
    base: &str,
    head: &str,
) -> PrepBundle {
    use caduceus::review::engine::prep::{build_prep, PrepInputs};

    let (mirror, runner, review_target) = prep_mirror_and_target(root, work, base, head).await;
    build_prep(
        &mirror,
        &runner,
        &review_target,
        PrepInputs {
            pr_title: "Title",
            pr_body: "body",
            discussion: "",
            prior_findings: vec![],
            cancel: None,
            max_changed_files: caduceus::review::engine::prep::MAX_CHANGED_FILES,
        },
    )
    .await
    .expect("build prep")
}

#[tokio::test]
async fn build_prep_typechange_file_to_symlink_is_included() {
    let root = tempdir("prep-typechange");
    let work = init_work_repo(&root);
    std::fs::write(work.join("main.txt"), "target body\n").expect("write main");
    std::fs::write(work.join("linkme.txt"), "regular\n").expect("write linkme");
    let base = commit_all(&work, "base");

    std::fs::remove_file(work.join("linkme.txt")).expect("remove linkme");
    std::os::unix::fs::symlink("main.txt", work.join("linkme.txt")).expect("symlink linkme");
    let head = commit_all(&work, "head");

    let bundle = bundle_range(&root, &work, &base, &head).await;
    assert_eq!(bundle.changed_files.len(), 1, "bundle: {bundle:?}");
    let changed = &bundle.changed_files[0];
    assert_eq!(changed.path, "linkme.txt");
    assert_eq!(changed.status, 'T');
    assert_eq!(changed.orig_path, None);
    // Git renders a typechange as a delete+create pair of diff
    // sections WITH hunks, so the mode-only collapse does not
    // apply: the diff is carried verbatim and the symlink
    // target lands as the single added line.
    assert!(
        changed.diff.contains("deleted file mode 100644")
            && changed.diff.contains("new file mode 120000"),
        "typechange diff keeps both sections: {}",
        changed.diff
    );
    assert_eq!(changed.added_lines.len(), 1, "changed: {changed:?}");
    assert_eq!(changed.added_lines[0].line, 1);
    assert_eq!(changed.added_lines[0].text, "main.txt");
    assert!(
        !bundle.skipped_files.iter().any(|s| s.path == "linkme.txt"),
        "typechange must not be skipped: {:?}",
        bundle.skipped_files
    );
}

#[tokio::test]
async fn build_prep_plain_rename_carries_orig_path() {
    let root = tempdir("prep-plain-rename");
    let work = init_work_repo(&root);
    let body: String = (0..20).map(|i| format!("line {i}\n")).collect();
    std::fs::write(work.join("orig.txt"), &body).expect("write orig");
    let base = commit_all(&work, "base");

    run_command(std::process::Command::new("git").current_dir(&work).args([
        "mv",
        "orig.txt",
        "renamed.txt",
    ]));
    let head = commit_all(&work, "head");

    let bundle = bundle_range(&root, &work, &base, &head).await;
    assert_eq!(bundle.changed_files.len(), 1, "bundle: {bundle:?}");
    let changed = &bundle.changed_files[0];
    assert_eq!(changed.path, "renamed.txt");
    assert_eq!(changed.status, 'R');
    assert_eq!(changed.orig_path.as_deref(), Some("orig.txt"));
}

#[tokio::test]
async fn build_prep_copy_surfaces_as_add() {
    // Mirror diff-names forces --find-renames only (no copy
    // detection): a copied file surfaces as a plain add under
    // the new path, never a 'C' record.
    let root = tempdir("prep-copy");
    let work = init_work_repo(&root);
    let body: String = (0..20).map(|i| format!("line {i}\n")).collect();
    std::fs::write(work.join("orig.txt"), &body).expect("write orig");
    let base = commit_all(&work, "base");

    std::fs::write(work.join("copy.txt"), &body).expect("write copy");
    let head = commit_all(&work, "head");

    let bundle = bundle_range(&root, &work, &base, &head).await;
    assert_eq!(bundle.changed_files.len(), 1, "bundle: {bundle:?}");
    let changed = &bundle.changed_files[0];
    assert_eq!(changed.path, "copy.txt");
    assert_eq!(changed.status, 'A');
    assert_eq!(changed.orig_path, None);
}

#[tokio::test]
async fn build_prep_newline_in_filename_round_trips() {
    let root = tempdir("prep-newline-name");
    let work = init_work_repo(&root);
    std::fs::write(work.join("seed.txt"), "seed\n").expect("write seed");
    let base = commit_all(&work, "base");

    std::fs::write(work.join("weird\nname.txt"), "one\ntwo\n").expect("write weird");
    let head = commit_all(&work, "head");

    let bundle = bundle_range(&root, &work, &base, &head).await;
    let hits: Vec<_> = bundle
        .changed_files
        .iter()
        .filter(|f| f.path == "weird\nname.txt")
        .collect();
    assert_eq!(hits.len(), 1, "bundle: {bundle:?}");
    assert_eq!(hits[0].status, 'A');
    let texts: Vec<&str> = hits[0]
        .added_lines
        .iter()
        .map(|l| l.text.as_str())
        .collect();
    assert_eq!(texts, vec!["one", "two"]);
}

/// E12 (H0-ECHO prep purity): `build_prep_timed` returns a
/// bundle byte-identical (struct-equal) to `build_prep` on the
/// same fixture — timings live on the sidecar, never the
/// bundle — and the listing/fetch split reconciles within
/// the embedding `prep_ms` wall.
#[tokio::test]
async fn e12_build_prep_timed_bundle_matches_build_prep() {
    use caduceus::config::Config;
    use caduceus::repo::mirror::BareMirror;
    use caduceus::review::engine::prep::{build_prep, build_prep_timed, PrepInputs};
    use caduceus::worktree::GitRunner;

    let root = tempdir("prep-e12-timed");
    let work = root.join("work");
    std::fs::create_dir_all(&work).expect("mkdir work");
    run_command(
        std::process::Command::new("git")
            .current_dir(&work)
            .args(["init", "-q", "-b", "main"]),
    );
    std::fs::write(work.join("main.txt"), "alpha\nbeta\n").expect("write main");
    let base = commit_all(&work, "base");
    std::fs::write(work.join("main.txt"), "alpha\nbeta\ngamma added\n").expect("rewrite main");
    let head = commit_all(&work, "head");

    let remote = root.join("remote.git");
    run_command(std::process::Command::new("git").args([
        "clone",
        "--bare",
        "-q",
        &work.to_string_lossy(),
        &remote.to_string_lossy(),
    ]));

    let mut cfg = Config::test_defaults(&root);
    cfg.repo_storage_root = root.join("repos");
    cfg.git_timeout_seconds = 30;
    let runner = GitRunner::new(&cfg);
    let remote_url = format!("file://{}", remote.display());
    let mirror = BareMirror::ensure(
        &runner,
        &cfg,
        "test-owner",
        "test-repo",
        &remote_url,
        "main",
    )
    .await
    .expect("ensure mirror");
    mirror.fetch_sha(&runner, &head).await.expect("fetch head");

    let review_target = ReviewTarget {
        repository: RepositoryId {
            owner: "test-owner".to_string(),
            repo: "test-repo".to_string(),
        },
        pull_request: 7,
        head_sha: head.clone(),
        base_sha: base.clone(),
        base_ref: "main".to_string(),
        merge_base: base.clone(),
    };
    let inputs = || PrepInputs {
        pr_title: "Title",
        pr_body: "body",
        discussion: "",
        prior_findings: vec![],
        cancel: None,
        max_changed_files: caduceus::review::engine::prep::MAX_CHANGED_FILES,
    };
    let plain = build_prep(&mirror, &runner, &review_target, inputs())
        .await
        .expect("build prep");
    let (timed, timings) = build_prep_timed(&mirror, &runner, &review_target, inputs())
        .await
        .expect("build prep timed");
    assert_eq!(timed, plain, "timed bundle is identical to plain bundle");
    assert!(
        timings
            .prep_listing_ms
            .saturating_add(timings.prep_fetch_ms)
            <= timings.prep_ms,
        "split reconciles within prep wall: {} + {} <= {}",
        timings.prep_listing_ms,
        timings.prep_fetch_ms,
        timings.prep_ms
    );
}

#[test]
fn prior_findings_projection_caps_at_max_prior_findings() {
    use caduceus::review::engine::prep::{prior_findings_from, MAX_PRIOR_FINDINGS};

    // C4 (prep seam): the projection takes at most
    // MAX_PRIOR_FINDINGS, in order.
    let findings: Vec<serde_json::Value> = (0..MAX_PRIOR_FINDINGS + 50)
        .map(|i| {
            serde_json::json!({
                "id": format!("prior-{i:03}"),
                "severity": "warning",
                "category": "correctness",
                "confidence": 80,
                "title": format!("prior-title-{i:03}"),
                "body": "body",
                "path": "src/a.rs",
                "line": 1,
                "line_end": 1,
                "symbol": null,
                "evidence": [],
                "repro": null,
                "remediation": null,
                "source_finder": "core",
                "verifier": null,
                "legacy": false,
                "finder_confidence": 80,
                "proposed_severity": null,
                "gate": null
            })
        })
        .collect();
    let doc: caduceus::review::ReviewResult = serde_json::from_value(serde_json::json!({
        "schema_version": 3,
        "status": "success",
        "review": { "verdict": "pass", "summary": "s", "findings": findings },
        "meta": {
            "engine_version": "test-1",
            "finder_model": null,
            "verifier_model": null,
            "synth_model": null,
            "usage": null,
            "tool_calls": 0,
            "started_at": null,
            "finished_at": null,
            "migrated_from_schema_version": null
        }
    }))
    .expect("v3 doc deserialises");

    let projected = prior_findings_from(&doc);
    assert_eq!(projected.len(), MAX_PRIOR_FINDINGS);
    assert_eq!(projected[0].id, "prior-000");
    assert_eq!(
        projected[MAX_PRIOR_FINDINGS - 1].id,
        format!("prior-{:03}", MAX_PRIOR_FINDINGS - 1)
    );
}

#[tokio::test]
async fn truncated_diff_names_listing_records_degraded_placeholder() {
    use caduceus::config::Config;
    use caduceus::repo::mirror::BareMirror;
    use caduceus::review::engine::prep::{build_prep, build_prep_with_diff_names_cap};
    use caduceus::worktree::GitRunner;

    // C7: a diff-names listing truncated at the byte cap
    // (driven through the capped seam at 8 bytes) records the
    // degraded placeholder in the skip manifest and the run
    // continues; the default cap on the same repo records no
    // placeholder and lands every change.
    let root = tempdir("prep-truncated-listing");
    let work = root.join("work");
    std::fs::create_dir_all(work.join("src")).expect("mkdir src");
    run_command(
        std::process::Command::new("git")
            .current_dir(&work)
            .args(["init", "-q", "-b", "main"]),
    );
    for name in ["a", "b", "c"] {
        std::fs::write(
            work.join(format!("src/{name}.rs")),
            format!("fn {name}() {{}}\n"),
        )
        .expect("write base file");
    }
    let base = commit_all(&work, "base");
    for name in ["a", "b", "c"] {
        std::fs::write(
            work.join(format!("src/{name}.rs")),
            format!("fn {name}() {{ println!(\"x\"); }}\n"),
        )
        .expect("write head file");
    }
    let head = commit_all(&work, "head");

    let remote = root.join("remote.git");
    run_command(std::process::Command::new("git").args([
        "clone",
        "--bare",
        "-q",
        &work.to_string_lossy(),
        &remote.to_string_lossy(),
    ]));
    let mut cfg = Config::test_defaults(&root);
    cfg.repo_storage_root = root.join("repos");
    cfg.git_timeout_seconds = 30;
    let runner = GitRunner::new(&cfg);
    let remote_url = format!("file://{}", remote.display());
    let mirror = BareMirror::ensure(
        &runner,
        &cfg,
        "test-owner",
        "test-repo",
        &remote_url,
        "main",
    )
    .await
    .expect("ensure mirror");
    mirror.fetch_sha(&runner, &head).await.expect("fetch head");
    let review_target = ReviewTarget {
        repository: RepositoryId {
            owner: "test-owner".to_string(),
            repo: "test-repo".to_string(),
        },
        pull_request: 7,
        head_sha: head.clone(),
        base_sha: base.clone(),
        base_ref: "main".to_string(),
        merge_base: base.clone(),
    };
    let inputs = || caduceus::review::engine::prep::PrepInputs {
        pr_title: "Title",
        pr_body: "",
        discussion: "",
        prior_findings: vec![],
        cancel: None,
        max_changed_files: caduceus::review::engine::prep::MAX_CHANGED_FILES,
    };

    let degraded = build_prep_with_diff_names_cap(&mirror, &runner, &review_target, inputs(), 8)
        .await
        .expect("degraded prep continues");
    assert!(
        degraded.skipped_files.iter().any(|s| {
            s.path == "(changed-file listing truncated at byte cap)"
                && s.reason == SkipReason::TooManyFiles
                && s.bytes.is_none()
        }),
        "degraded placeholder recorded: {:?}",
        degraded.skipped_files
    );

    let clean = build_prep(&mirror, &runner, &review_target, inputs())
        .await
        .expect("clean prep");
    assert!(
        !clean
            .skipped_files
            .iter()
            .any(|s| s.path == "(changed-file listing truncated at byte cap)"),
        "no placeholder at the const cap: {:?}",
        clean.skipped_files
    );
    assert_eq!(
        clean.changed_files.len(),
        3,
        "control repo changes all land"
    );
}

#[tokio::test]
async fn unknown_status_listing_records_unknown_status_placeholder() {
    use caduceus::config::Config;
    use caduceus::repo::mirror::{parse_diff_names_output, BareMirror, DiffListingDegradation};
    use caduceus::review::engine::prep::build_prep_with_diff_names;
    use caduceus::worktree::GitRunner;

    // An unknown name-status letter degrades the
    // listing as UnknownStatus (parser pin in mirror_test); prep
    // records its own placeholder/reason for that cause instead
    // of the byte-cap truncation one, and the parsed prefix file
    // still lands. Real git never emits an unknown letter, so
    // the listing is driven through the pre-parsed seam.
    let root = tempdir("prep-unknown-status-listing");
    let work = root.join("work");
    std::fs::create_dir_all(work.join("src")).expect("mkdir src");
    run_command(
        std::process::Command::new("git")
            .current_dir(&work)
            .args(["init", "-q", "-b", "main"]),
    );
    std::fs::write(work.join("src/a.rs"), "fn a() {}\n").expect("write base file");
    let base = commit_all(&work, "base");
    std::fs::write(work.join("src/a.rs"), "fn a() { println!(\"x\"); }\n")
        .expect("write head file");
    let head = commit_all(&work, "head");

    let remote = root.join("remote.git");
    run_command(std::process::Command::new("git").args([
        "clone",
        "--bare",
        "-q",
        &work.to_string_lossy(),
        &remote.to_string_lossy(),
    ]));
    let mut cfg = Config::test_defaults(&root);
    cfg.repo_storage_root = root.join("repos");
    cfg.git_timeout_seconds = 30;
    let runner = GitRunner::new(&cfg);
    let remote_url = format!("file://{}", remote.display());
    let mirror = BareMirror::ensure(
        &runner,
        &cfg,
        "test-owner",
        "test-repo",
        &remote_url,
        "main",
    )
    .await
    .expect("ensure mirror");
    mirror.fetch_sha(&runner, &head).await.expect("fetch head");
    let review_target = ReviewTarget {
        repository: RepositoryId {
            owner: "test-owner".to_string(),
            repo: "test-repo".to_string(),
        },
        pull_request: 7,
        head_sha: head.clone(),
        base_sha: base.clone(),
        base_ref: "main".to_string(),
        merge_base: base.clone(),
    };
    let inputs = || caduceus::review::engine::prep::PrepInputs {
        pr_title: "Title",
        pr_body: "",
        discussion: "",
        prior_findings: vec![],
        cancel: None,
        max_changed_files: caduceus::review::engine::prep::MAX_CHANGED_FILES,
    };

    let (names, degradation) =
        parse_diff_names_output(b"M\0src/a.rs\0X\0src/x.rs\0A\0src/b.rs\0", false);
    assert_eq!(degradation, DiffListingDegradation::UnknownStatus);

    let bundle = build_prep_with_diff_names(
        &mirror,
        &runner,
        &review_target,
        inputs(),
        names,
        degradation,
    )
    .await
    .expect("prep continues degraded");
    assert!(
        bundle.skipped_files.iter().any(|s| {
            s.path == "(changed-file listing stopped at unknown status)"
                && s.reason == SkipReason::UnknownStatus
                && s.bytes.is_none()
        }),
        "unknown-status placeholder recorded: {:?}",
        bundle.skipped_files
    );
    assert!(
        !bundle
            .skipped_files
            .iter()
            .any(|s| s.path.contains("truncated")),
        "cause not misstated as truncation: {:?}",
        bundle.skipped_files
    );
    assert!(
        bundle.changed_files.iter().any(|f| f.path == "src/a.rs"),
        "parsed prefix lands: {:?}",
        bundle.changed_files
    );
}

#[test]
fn skip_bytes_unknown_marker_wire_shape() {
    // C10: path-only skips carry explicit unknown (null);
    // content skips carry the real size; legacy numeric wire
    // decodes as Some(n).
    let bundle = PrepBundle {
        schema_version: caduceus::review::engine::prep::PREP_BUNDLE_SCHEMA_VERSION,
        target: target(),
        pr_title: String::new(),
        pr_body: String::new(),
        discussion: String::new(),
        changed_files: vec![],
        skipped_files: vec![
            SkippedFile {
                path: "src/a.rs".to_string(),
                reason: SkipReason::SecretFile,
                bytes: None,
            },
            SkippedFile {
                path: "src/b.rs".to_string(),
                reason: SkipReason::Generated,
                bytes: Some(7),
            },
        ],
        prior_findings: vec![],
    };
    let json = serde_json::to_string(&bundle).expect("serialize bundle");
    assert!(
        json.contains("\"bytes\":null"),
        "unknown marker on wire: {json}"
    );
    assert!(json.contains("\"bytes\":7"), "known size on wire: {json}");
    let legacy = json.replace("\"bytes\":null", "\"bytes\":0");
    let back: PrepBundle = serde_json::from_str(&legacy).expect("legacy numeric bytes decode");
    assert_eq!(back.skipped_files[0].bytes, Some(0));
    assert_eq!(back.skipped_files[1].bytes, Some(7));
}

#[tokio::test]
async fn rename_from_lockfile_and_vendor_origins_are_skipped() {
    use caduceus::config::Config;
    use caduceus::repo::mirror::BareMirror;
    use caduceus::review::engine::prep::build_prep;
    use caduceus::worktree::GitRunner;

    // C8: rename origins are classified like secret origins —
    // a renamed lockfile/vendor file must not leak its diff
    // under a clean name; a plain rename still lands included.
    let root = tempdir("prep-rename-origins");
    let work = root.join("work");
    std::fs::create_dir_all(work.join("src")).expect("mkdir src");
    std::fs::create_dir_all(work.join("vendor")).expect("mkdir vendor");
    run_command(
        std::process::Command::new("git")
            .current_dir(&work)
            .args(["init", "-q", "-b", "main"]),
    );
    std::fs::write(work.join("package-lock.json"), "{}\n").expect("lockfile base");
    std::fs::write(work.join("vendor/lib.rs"), "pub fn v() {}\n").expect("vendor base");
    std::fs::write(work.join("src/old.rs"), "fn old() {}\n").expect("old base");
    std::fs::write(work.join("src/main.rs"), "fn main() {}\n").expect("main base");
    let base = commit_all(&work, "base");
    std::fs::rename(work.join("package-lock.json"), work.join("src/data.json"))
        .expect("rename lockfile");
    std::fs::rename(work.join("vendor/lib.rs"), work.join("src/lib.rs")).expect("rename vendor");
    std::fs::rename(work.join("src/old.rs"), work.join("src/new.rs")).expect("rename plain");
    std::fs::write(work.join("src/main.rs"), "fn main() { println!(\"x\"); }\n")
        .expect("main head");
    let head = commit_all(&work, "head");

    let remote = root.join("remote.git");
    run_command(std::process::Command::new("git").args([
        "clone",
        "--bare",
        "-q",
        &work.to_string_lossy(),
        &remote.to_string_lossy(),
    ]));
    let mut cfg = Config::test_defaults(&root);
    cfg.repo_storage_root = root.join("repos");
    cfg.git_timeout_seconds = 30;
    let runner = GitRunner::new(&cfg);
    let remote_url = format!("file://{}", remote.display());
    let mirror = BareMirror::ensure(
        &runner,
        &cfg,
        "test-owner",
        "test-repo",
        &remote_url,
        "main",
    )
    .await
    .expect("ensure mirror");
    mirror.fetch_sha(&runner, &head).await.expect("fetch head");
    let review_target = ReviewTarget {
        repository: RepositoryId {
            owner: "test-owner".to_string(),
            repo: "test-repo".to_string(),
        },
        pull_request: 7,
        head_sha: head.clone(),
        base_sha: base.clone(),
        base_ref: "main".to_string(),
        merge_base: base.clone(),
    };
    let bundle = build_prep(
        &mirror,
        &runner,
        &review_target,
        caduceus::review::engine::prep::PrepInputs {
            pr_title: "Title",
            pr_body: "",
            discussion: "",
            prior_findings: vec![],
            cancel: None,
            max_changed_files: caduceus::review::engine::prep::MAX_CHANGED_FILES,
        },
    )
    .await
    .expect("build prep");

    assert!(
        bundle
            .skipped_files
            .iter()
            .any(|s| s.path == "src/data.json" && s.reason == SkipReason::Lockfile),
        "renamed lockfile skipped as lockfile: {:?}",
        bundle.skipped_files
    );
    assert!(
        bundle
            .skipped_files
            .iter()
            .any(|s| s.path == "src/lib.rs" && s.reason == SkipReason::Vendor),
        "renamed vendor file skipped as vendor: {:?}",
        bundle.skipped_files
    );
    let plain = bundle
        .changed_files
        .iter()
        .find(|f| f.path == "src/new.rs")
        .expect("plain rename included");
    assert_eq!(plain.orig_path.as_deref(), Some("src/old.rs"));
    assert!(
        !bundle
            .changed_files
            .iter()
            .any(|f| f.path == "src/data.json" || f.path == "src/lib.rs"),
        "renamed lockfile/vendor diffs never included: {:?}",
        bundle
            .changed_files
            .iter()
            .map(|f| &f.path)
            .collect::<Vec<_>>()
    );
}

#[tokio::test]
async fn deleted_and_mode_only_do_not_consume_changed_file_slots() {
    use caduceus::config::Config;
    use caduceus::repo::mirror::BareMirror;
    use caduceus::review::engine::prep::build_prep;
    use caduceus::worktree::GitRunner;

    // C12: MAX_CHANGED_FILES + 2 deleted files (derived from
    // the const, never a hardcoded count that could go vacuous
    // if the const rises) plus a mode-only change must not
    // squeeze out the included file enumerated after them.
    let root = tempdir("prep-slot-accounting");
    let work = root.join("work");
    std::fs::create_dir_all(&work).expect("mkdir");
    run_command(
        std::process::Command::new("git")
            .current_dir(&work)
            .args(["init", "-q", "-b", "main"]),
    );
    for i in 0..(caduceus::review::engine::prep::MAX_CHANGED_FILES + 2) {
        std::fs::write(work.join(format!("a{i:03}.rs")), "x\n").expect("write deleted-to-be");
    }
    std::fs::write(work.join("m.sh"), "echo hi\n").expect("write script");
    std::fs::write(work.join("z.rs"), "fn z() {}\n").expect("write z base");
    let base = commit_all(&work, "base");
    for i in 0..(caduceus::review::engine::prep::MAX_CHANGED_FILES + 2) {
        std::fs::remove_file(work.join(format!("a{i:03}.rs"))).expect("delete file");
    }
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = std::fs::metadata(work.join("m.sh"))
            .expect("script meta")
            .permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(work.join("m.sh"), perms).expect("chmod script");
    }
    std::fs::write(work.join("z.rs"), "fn z() { println!(\"z\"); }\n").expect("z head");
    let head = commit_all(&work, "head");

    let remote = root.join("remote.git");
    run_command(std::process::Command::new("git").args([
        "clone",
        "--bare",
        "-q",
        &work.to_string_lossy(),
        &remote.to_string_lossy(),
    ]));
    let mut cfg = Config::test_defaults(&root);
    cfg.repo_storage_root = root.join("repos");
    cfg.git_timeout_seconds = 30;
    let runner = GitRunner::new(&cfg);
    let remote_url = format!("file://{}", remote.display());
    let mirror = BareMirror::ensure(
        &runner,
        &cfg,
        "test-owner",
        "test-repo",
        &remote_url,
        "main",
    )
    .await
    .expect("ensure mirror");
    mirror.fetch_sha(&runner, &head).await.expect("fetch head");
    let review_target = ReviewTarget {
        repository: RepositoryId {
            owner: "test-owner".to_string(),
            repo: "test-repo".to_string(),
        },
        pull_request: 7,
        head_sha: head.clone(),
        base_sha: base.clone(),
        base_ref: "main".to_string(),
        merge_base: base.clone(),
    };
    let bundle = build_prep(
        &mirror,
        &runner,
        &review_target,
        caduceus::review::engine::prep::PrepInputs {
            pr_title: "Title",
            pr_body: "",
            discussion: "",
            prior_findings: vec![],
            cancel: None,
            max_changed_files: caduceus::review::engine::prep::MAX_CHANGED_FILES,
        },
    )
    .await
    .expect("build prep");

    let zed = bundle
        .changed_files
        .iter()
        .find(|f| f.path == "z.rs")
        .expect("included file after MAX+2 deleted + mode-only must land");
    assert!(!zed.diff.is_empty(), "included file carries its diff");
    let mode_only = bundle
        .changed_files
        .iter()
        .find(|f| f.path == "m.sh")
        .expect("mode-only file included name-only");
    assert!(mode_only.diff.is_empty(), "mode-only carries no diff text");
    assert!(
        !bundle
            .skipped_files
            .iter()
            .any(|s| s.path == "z.rs" || s.path == "m.sh"),
        "neither file squeezed out by slot accounting: {:?}",
        bundle.skipped_files
    );
}

#[tokio::test]
async fn mode_only_entries_bounded_by_changed_file_total() {
    use caduceus::config::Config;
    use caduceus::repo::mirror::BareMirror;
    use caduceus::review::engine::prep::build_prep;
    use caduceus::worktree::GitRunner;

    // Mode-only entries count toward the
    // inclusion bound (deleted entries alone are slot-free) —
    // a chmod-only PR past MAX_CHANGED_FILES must report
    // the excess skipped instead of fetching a diff per file
    // up to MAX_RAW_CHANGED_FILES.
    let cap = caduceus::review::engine::prep::MAX_CHANGED_FILES;
    let root = tempdir("prep-mode-only-bound");
    let work = root.join("work");
    std::fs::create_dir_all(&work).expect("mkdir");
    run_command(
        std::process::Command::new("git")
            .current_dir(&work)
            .args(["init", "-q", "-b", "main"]),
    );
    for i in 0..(cap + 5) {
        std::fs::write(work.join(format!("s{i:03}.sh")), "echo hi\n").expect("write script");
    }
    let base = commit_all(&work, "base");
    {
        use std::os::unix::fs::PermissionsExt;
        for i in 0..(cap + 5) {
            let path = work.join(format!("s{i:03}.sh"));
            let mut perms = std::fs::metadata(&path).expect("script meta").permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&path, perms).expect("chmod script");
        }
    }
    let head = commit_all(&work, "head");

    let remote = root.join("remote.git");
    run_command(std::process::Command::new("git").args([
        "clone",
        "--bare",
        "-q",
        &work.to_string_lossy(),
        &remote.to_string_lossy(),
    ]));
    let mut cfg = Config::test_defaults(&root);
    cfg.repo_storage_root = root.join("repos");
    cfg.git_timeout_seconds = 30;
    let runner = GitRunner::new(&cfg);
    let remote_url = format!("file://{}", remote.display());
    let mirror = BareMirror::ensure(
        &runner,
        &cfg,
        "test-owner",
        "test-repo",
        &remote_url,
        "main",
    )
    .await
    .expect("ensure mirror");
    mirror.fetch_sha(&runner, &head).await.expect("fetch head");
    let review_target = ReviewTarget {
        repository: RepositoryId {
            owner: "test-owner".to_string(),
            repo: "test-repo".to_string(),
        },
        pull_request: 7,
        head_sha: head.clone(),
        base_sha: base.clone(),
        base_ref: "main".to_string(),
        merge_base: base.clone(),
    };
    let bundle = build_prep(
        &mirror,
        &runner,
        &review_target,
        caduceus::review::engine::prep::PrepInputs {
            pr_title: "Title",
            pr_body: "",
            discussion: "",
            prior_findings: vec![],
            cancel: None,
            max_changed_files: caduceus::review::engine::prep::MAX_CHANGED_FILES,
        },
    )
    .await
    .expect("build prep");

    assert_eq!(
        bundle.changed_files.len(),
        cap,
        "mode-only entries bounded by the inclusion cap"
    );
    assert!(
        bundle.changed_files.iter().all(|f| f.diff.is_empty()),
        "all entries are mode-only name-only includes"
    );
    let skipped_mode_only = bundle
        .skipped_files
        .iter()
        .filter(|s| s.reason == SkipReason::TooManyFiles)
        .count();
    assert_eq!(
        skipped_mode_only, 5,
        "over-cap mode-only entries reported skipped: {:?}",
        bundle.skipped_files
    );
}

#[tokio::test]
async fn build_prep_respects_non_default_max_changed_files() {
    use caduceus::config::Config;
    use caduceus::repo::mirror::BareMirror;
    use caduceus::review::engine::prep::{build_prep, PrepInputs};
    use caduceus::worktree::GitRunner;

    let root = tempdir("prep-custom-max-changed-files");
    let work = root.join("work");
    std::fs::create_dir_all(&work).expect("mkdir");
    run_command(
        std::process::Command::new("git")
            .current_dir(&work)
            .args(["init", "-q", "-b", "main"]),
    );
    std::fs::write(work.join("deleted.rs"), "fn gone() {}\n").expect("write deleted");
    for i in 0..5 {
        std::fs::write(work.join(format!("f{i}.rs")), format!("fn f{i}() {{}}\n"))
            .expect("write base file");
    }
    let base = commit_all(&work, "base");
    std::fs::remove_file(work.join("deleted.rs")).expect("remove deleted");
    for i in 0..5 {
        std::fs::write(
            work.join(format!("f{i}.rs")),
            format!("fn f{i}() {{ println!(\"{i}\"); }}\n"),
        )
        .expect("modify file");
    }
    let head = commit_all(&work, "head");

    let remote = root.join("remote.git");
    run_command(std::process::Command::new("git").args([
        "clone",
        "--bare",
        "-q",
        &work.to_string_lossy(),
        &remote.to_string_lossy(),
    ]));
    let mut cfg = Config::test_defaults(&root);
    cfg.repo_storage_root = root.join("repos");
    cfg.git_timeout_seconds = 30;
    let runner = GitRunner::new(&cfg);
    let remote_url = format!("file://{}", remote.display());
    let mirror = BareMirror::ensure(
        &runner,
        &cfg,
        "test-owner",
        "test-repo",
        &remote_url,
        "main",
    )
    .await
    .expect("ensure mirror");
    mirror.fetch_sha(&runner, &head).await.expect("fetch head");
    let review_target = ReviewTarget {
        repository: RepositoryId {
            owner: "test-owner".to_string(),
            repo: "test-repo".to_string(),
        },
        pull_request: 7,
        head_sha: head.clone(),
        base_sha: base.clone(),
        base_ref: "main".to_string(),
        merge_base: base.clone(),
    };
    let bundle = build_prep(
        &mirror,
        &runner,
        &review_target,
        PrepInputs {
            pr_title: "Title",
            pr_body: "",
            discussion: "",
            prior_findings: vec![],
            cancel: None,
            max_changed_files: 2,
        },
    )
    .await
    .expect("build prep");

    let non_deleted: Vec<&str> = bundle
        .changed_files
        .iter()
        .filter(|f| f.status != 'D')
        .map(|f| f.path.as_str())
        .collect();
    assert_eq!(
        non_deleted.len(),
        2,
        "only 2 non-deleted files included: {non_deleted:?}"
    );
    assert!(
        bundle
            .changed_files
            .iter()
            .any(|f| f.path == "deleted.rs" && f.status == 'D' && f.diff.is_empty()),
        "deleted file remains slot-free: {:?}",
        bundle.changed_files
    );
    let too_many: Vec<_> = bundle
        .skipped_files
        .iter()
        .filter(|s| s.reason == SkipReason::TooManyFiles)
        .collect();
    assert_eq!(
        too_many.len(),
        3,
        "remaining 3 non-deleted files skipped unloaded: {too_many:?}"
    );
    assert!(
        too_many.iter().all(|s| s.bytes.is_none()),
        "over-cap skips are unloaded (bytes: None): {too_many:?}"
    );
}

/// Wave-scheduling equivalence: with a tight `max_changed_files`
/// over a mix of binary, secret, ok, generated, lockfile, big,
/// deleted, and overflow files, the batched wave loop must produce
/// the exact same `changed_files` and `skipped_files` (order
/// included) as the sequential per-file loop did.
#[tokio::test]
async fn build_prep_slot_freeing_waves_and_skip_order_match_sequential() {
    use caduceus::config::Config;
    use caduceus::repo::mirror::BareMirror;
    use caduceus::review::engine::prep::{build_prep, PrepInputs};
    use caduceus::worktree::GitRunner;

    let root = tempdir("prep-wave-order");
    let work = root.join("work");
    std::fs::create_dir_all(&work).expect("mkdir");
    run_command(
        std::process::Command::new("git")
            .current_dir(&work)
            .args(["init", "-q", "-b", "main"]),
    );

    // Base: files that will be modified, plus ones that will be
    // deleted or left for the head to add.
    std::fs::write(work.join("a_bin.dat"), b"\x00\x01base").expect("write a_bin base");
    std::fs::write(work.join("b.env"), "SECRET=base\n").expect("write b.env base");
    std::fs::write(work.join("c_ok.rs"), "fn c() {}\n").expect("write c_ok base");
    std::fs::write(work.join("d_gen.rs"), "// old\n").expect("write d_gen base");
    std::fs::write(work.join("e.lock"), "lock-v1\n").expect("write e.lock base");
    std::fs::write(work.join("f_ok.rs"), "fn f() {}\n").expect("write f_ok base");
    std::fs::write(work.join("g_big.txt"), "small\n").expect("write g_big base");
    std::fs::write(work.join("h_ok.rs"), "fn h() {}\n").expect("write h_ok base");
    std::fs::write(work.join("i_overflow.rs"), "fn i() {}\n").expect("write i base");
    std::fs::write(work.join("j_del.rs"), "fn j() {}\n").expect("write j_del base");
    let base = commit_all(&work, "base");

    // Head: modify everything into its target shape.
    std::fs::write(work.join("a_bin.dat"), b"\x00\x01\x02\x03bin").expect("write a_bin head");
    std::fs::write(work.join("b.env"), "SECRET=head\n").expect("write b.env head");
    std::fs::write(work.join("c_ok.rs"), "fn c() { println!(\"c\"); }\n").expect("write c head");
    std::fs::write(
        work.join("d_gen.rs"),
        "// Code generated by tool. DO NOT EDIT.\nfn d() {}\n",
    )
    .expect("write d head");
    std::fs::write(work.join("e.lock"), "lock-v2\n").expect("write e.lock head");
    std::fs::write(work.join("f_ok.rs"), "fn f() { println!(\"f\"); }\n").expect("write f head");
    let mut big = String::from("small\n");
    for i in 0..20_000 {
        big.push_str(&format!("big line {i} padding padding padding\n"));
    }
    std::fs::write(work.join("g_big.txt"), &big).expect("write g head");
    std::fs::write(work.join("h_ok.rs"), "fn h() { println!(\"h\"); }\n").expect("write h head");
    std::fs::write(work.join("i_overflow.rs"), "fn i() { println!(\"i\"); }\n")
        .expect("write i head");
    std::fs::remove_file(work.join("j_del.rs")).expect("delete j");
    let head = commit_all(&work, "head");

    let remote = root.join("remote.git");
    run_command(std::process::Command::new("git").args([
        "clone",
        "--bare",
        "-q",
        &work.to_string_lossy(),
        &remote.to_string_lossy(),
    ]));
    let mut cfg = Config::test_defaults(&root);
    cfg.repo_storage_root = root.join("repos");
    cfg.git_timeout_seconds = 30;
    let runner = GitRunner::new(&cfg);
    let remote_url = format!("file://{}", remote.display());
    let mirror = BareMirror::ensure(
        &runner,
        &cfg,
        "test-owner",
        "test-repo",
        &remote_url,
        "main",
    )
    .await
    .expect("ensure mirror");
    mirror.fetch_sha(&runner, &head).await.expect("fetch head");
    let review_target = ReviewTarget {
        repository: RepositoryId {
            owner: "test-owner".to_string(),
            repo: "test-repo".to_string(),
        },
        pull_request: 7,
        head_sha: head.clone(),
        base_sha: base.clone(),
        base_ref: "main".to_string(),
        merge_base: base.clone(),
    };

    // max_changed_files = 3: only 3 non-deleted, non-skipped files
    // can be included. The rest must be skipped with the right
    // reasons in the right order.
    let bundle = build_prep(
        &mirror,
        &runner,
        &review_target,
        PrepInputs {
            pr_title: "Title",
            pr_body: "",
            discussion: "",
            prior_findings: vec![],
            cancel: None,
            max_changed_files: 3,
        },
    )
    .await
    .expect("build prep");

    // Git emits names in path-sorted order:
    // a_bin.dat, b.env, c_ok.rs, d_gen.rs, e.lock, f_ok.rs,
    // g_big.txt, h_ok.rs, i_overflow.rs, j_del.rs
    //
    // Expected outcome per file:
    //   a_bin.dat  -> Binary skip (bytes: Some)
    //   b.env      -> SecretFile skip (bytes: None)
    //   c_ok.rs    -> included (slot 1)
    //   d_gen.rs   -> Generated skip (bytes: Some)
    //   e.lock     -> Lockfile skip (bytes: None)
    //   f_ok.rs    -> included (slot 2)
    //   g_big.txt  -> OversizedDiff skip (bytes: Some, >256KiB)
    //   h_ok.rs    -> included (slot 3)
    //   i_overflow.rs -> TooManyFiles skip (bytes: None, slots exhausted)
    //   j_del.rs   -> Deleted, name-only include (slot-free)

    let changed_paths: Vec<&str> = bundle
        .changed_files
        .iter()
        .map(|f| f.path.as_str())
        .collect();
    assert!(
        changed_paths.contains(&"c_ok.rs"),
        "c_ok.rs included: {changed_paths:?}"
    );
    assert!(
        changed_paths.contains(&"f_ok.rs"),
        "f_ok.rs included: {changed_paths:?}"
    );
    assert!(
        changed_paths.contains(&"h_ok.rs"),
        "h_ok.rs included: {changed_paths:?}"
    );
    assert!(
        changed_paths.contains(&"j_del.rs"),
        "j_del.rs deleted-included: {changed_paths:?}"
    );
    let non_deleted_count = bundle
        .changed_files
        .iter()
        .filter(|f| f.status != 'D')
        .count();
    assert_eq!(
        non_deleted_count, 3,
        "exactly 3 non-deleted included: {changed_paths:?}"
    );

    let deleted = bundle
        .changed_files
        .iter()
        .find(|f| f.path == "j_del.rs")
        .expect("j_del.rs present");
    assert_eq!(deleted.status, 'D');
    assert!(deleted.diff.is_empty());

    // Verify skip reasons and order.
    let skip_map: std::collections::HashMap<&str, (SkipReason, Option<usize>)> = bundle
        .skipped_files
        .iter()
        .map(|s| (s.path.as_str(), (s.reason, s.bytes)))
        .collect();

    assert!(
        matches!(
            skip_map.get("a_bin.dat"),
            Some((SkipReason::Binary, Some(_)))
        ),
        "a_bin.dat Binary with bytes: {skip_map:?}"
    );
    assert!(
        matches!(skip_map.get("b.env"), Some((SkipReason::SecretFile, None))),
        "b.env SecretFile no bytes: {skip_map:?}"
    );
    assert!(
        matches!(
            skip_map.get("d_gen.rs"),
            Some((SkipReason::Generated, Some(_)))
        ),
        "d_gen.rs Generated with bytes: {skip_map:?}"
    );
    assert!(
        matches!(skip_map.get("e.lock"), Some((SkipReason::Lockfile, None))),
        "e.lock Lockfile no bytes: {skip_map:?}"
    );
    assert!(
        matches!(
            skip_map.get("g_big.txt"),
            Some((SkipReason::OversizedDiff, Some(_)))
        ),
        "g_big.txt OversizedDiff with bytes: {skip_map:?}"
    );
    assert!(
        matches!(
            skip_map.get("i_overflow.rs"),
            Some((SkipReason::TooManyFiles, None))
        ),
        "i_overflow.rs TooManyFiles no bytes: {skip_map:?}"
    );

    // Skip order must match git's path-sorted enumeration order.
    let skip_paths: Vec<&str> = bundle
        .skipped_files
        .iter()
        .map(|s| s.path.as_str())
        .collect();
    assert_eq!(
        skip_paths,
        vec![
            "a_bin.dat",
            "b.env",
            "d_gen.rs",
            "e.lock",
            "g_big.txt",
            "i_overflow.rs"
        ],
        "skip order matches enumeration: {skip_paths:?}"
    );
}

/// A tiny per-spawn batch cap forces the bisection path inside
/// `diff_files_batch_capped`; the resulting bundle must be identical
/// to the default-cap bundle over a mixed fixture.
#[tokio::test]
async fn build_prep_with_small_batch_cap_matches_default_bundle() {
    use caduceus::config::Config;
    use caduceus::repo::mirror::BareMirror;
    use caduceus::review::engine::prep::{build_prep, build_prep_with_diff_batch_cap, PrepInputs};
    use caduceus::worktree::GitRunner;

    let root = tempdir("prep-small-batch-cap");
    let work = root.join("work");
    std::fs::create_dir_all(&work).expect("mkdir");
    run_command(
        std::process::Command::new("git")
            .current_dir(&work)
            .args(["init", "-q", "-b", "main"]),
    );

    std::fs::write(work.join("small.txt"), "line1\n").expect("write small base");
    std::fs::write(work.join("medium.txt"), "m1\nm2\n").expect("write medium base");
    std::fs::write(work.join("binary.dat"), b"\x00\x01base").expect("write bin base");
    std::fs::write(work.join("mode.sh"), "echo hi\n").expect("write mode base");
    std::fs::write(work.join("typechange.txt"), "becomes symlink\n").expect("write tc base");
    let spaced = work.join("dir with space");
    std::fs::create_dir_all(&spaced).expect("mkdir spaced");
    std::fs::write(spaced.join("spaced.txt"), "spaced\n").expect("write spaced base");
    std::fs::write(work.join("caf\u{e9}.txt"), "unicode\n").expect("write unicode base");
    let base = commit_all(&work, "base");

    run_command(std::process::Command::new("git").current_dir(&work).args([
        "mv",
        "small.txt",
        "renamed.txt",
    ]));
    std::fs::write(work.join("renamed.txt"), "line1\nline2 added\n").expect("write rename head");
    let mut medium = String::from("m1\nm2\n");
    for i in 0..500 {
        medium.push_str(&format!("medium line {i} padding\n"));
    }
    std::fs::write(work.join("medium.txt"), &medium).expect("write medium head");
    std::fs::write(work.join("binary.dat"), b"\x00\x01\x02head").expect("write bin head");
    let mut perms = std::fs::metadata(work.join("mode.sh"))
        .expect("meta")
        .permissions();
    use std::os::unix::fs::PermissionsExt;
    perms.set_mode(0o755);
    std::fs::set_permissions(work.join("mode.sh"), perms).expect("chmod");
    std::fs::remove_file(work.join("typechange.txt")).expect("rm tc");
    std::os::unix::fs::symlink("medium.txt", work.join("typechange.txt")).expect("symlink tc");
    std::fs::write(spaced.join("spaced.txt"), "spaced\nchanged\n").expect("write spaced head");
    std::fs::write(work.join("caf\u{e9}.txt"), "unicode\nchanged\n").expect("write unicode head");
    std::fs::write(work.join("brand_new.txt"), "new\n").expect("write new");
    let head = commit_all(&work, "head");

    let remote = root.join("remote.git");
    run_command(std::process::Command::new("git").args([
        "clone",
        "--bare",
        "-q",
        &work.to_string_lossy(),
        &remote.to_string_lossy(),
    ]));
    let mut cfg = Config::test_defaults(&root);
    cfg.repo_storage_root = root.join("repos");
    cfg.git_timeout_seconds = 30;
    let runner = GitRunner::new(&cfg);
    let remote_url = format!("file://{}", remote.display());
    let mirror = BareMirror::ensure(
        &runner,
        &cfg,
        "test-owner",
        "test-repo",
        &remote_url,
        "main",
    )
    .await
    .expect("ensure mirror");
    mirror.fetch_sha(&runner, &head).await.expect("fetch head");
    let review_target = ReviewTarget {
        repository: RepositoryId {
            owner: "test-owner".to_string(),
            repo: "test-repo".to_string(),
        },
        pull_request: 7,
        head_sha: head.clone(),
        base_sha: base.clone(),
        base_ref: "main".to_string(),
        merge_base: base.clone(),
    };

    let inputs = |max: usize| PrepInputs {
        pr_title: "Title",
        pr_body: "",
        discussion: "",
        prior_findings: vec![],
        cancel: None,
        max_changed_files: max,
    };

    let default_bundle = build_prep(&mirror, &runner, &review_target, inputs(300))
        .await
        .expect("default build_prep");
    let small_cap_bundle =
        build_prep_with_diff_batch_cap(&mirror, &runner, &review_target, inputs(300), 512)
            .await
            .expect("small-cap build_prep");

    assert_eq!(
        default_bundle.changed_files, small_cap_bundle.changed_files,
        "changed_files identical under small batch cap"
    );
    assert_eq!(
        default_bundle.skipped_files, small_cap_bundle.skipped_files,
        "skipped_files identical under small batch cap"
    );
}
