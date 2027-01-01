//! Integration tests for the mirror reader helpers
//! (tree listing, OID blob reads, fixed-string grep, two-endpoint
//! diff files).

use caduceus::config::Config;
use caduceus::repo::mirror::BareMirror;
use caduceus::worktree::GitRunner;
#[path = "../fixtures/mod.rs"]
mod fixtures;
#[path = "../fixtures/git_commit.rs"]
pub mod git_commit;

use fixtures::tempdir;
use git_commit::run_command;
use std::path::Path;
use std::process::Command;

fn git_stdout(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .current_dir(dir)
        .args(args)
        .output()
        .expect("spawn git");
    assert!(
        output.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

fn commit_all(dir: &Path, message: &str) -> String {
    Command::new("git")
        .current_dir(dir)
        .args(["add", "-A"])
        .output()
        .expect("git add");
    run_command(Command::new("git").current_dir(dir).args([
        "-c",
        "user.name=Test",
        "-c",
        "user.email=t@t",
        "-c",
        "commit.gpgsign=false",
        "commit",
        "-q",
        "-m",
        message,
    ]));
    git_stdout(dir, &["rev-parse", "HEAD"])
}

/// Work repo with two commits, then a bare clone as the remote.
/// Base changes `main.txt`; head adds a spaced path, a symlink,
/// and a `.env` file. Returns `(remote_dir, base_sha, head_sha)`.
fn init_remote_with_tree(root: &Path) -> (std::path::PathBuf, String, String) {
    let work = root.join("work");
    std::fs::create_dir_all(&work).expect("mkdir work");
    run_command(
        Command::new("git")
            .current_dir(&work)
            .args(["init", "-q", "-b", "main"]),
    );
    std::fs::write(work.join("main.txt"), "hello world\nsecond line\n").expect("write main");
    let base = commit_all(&work, "base");

    std::fs::write(
        work.join("main.txt"),
        "hello world\nsecond line\nthird world line\nrun with -e flag\n",
    )
    .expect("rewrite main");
    let spaced_dir = work.join("dir with space");
    std::fs::create_dir_all(&spaced_dir).expect("mkdir spaced");
    std::fs::write(spaced_dir.join("a file.txt"), "world again\n").expect("write spaced");
    std::os::unix::fs::symlink("main.txt", work.join("link-to-main")).expect("symlink");
    std::fs::write(work.join(".env"), "API_KEY=supersecret\n").expect("write env");
    // Byte-cap fixture: three ~40 KiB hit lines (needle
    // unique to this file, so "world" counts elsewhere are exact).
    let huge: String = (1..=3)
        .map(|_| format!("cad57phantom {}\n", "x".repeat(40_000)))
        .collect();
    std::fs::write(work.join("huge.txt"), huge).expect("write huge");
    let head = commit_all(&work, "head");

    let remote = root.join("remote.git");
    run_command(Command::new("git").args([
        "clone",
        "--bare",
        "-q",
        &work.to_string_lossy(),
        &remote.to_string_lossy(),
    ]));
    (remote, base, head)
}

async fn setup_mirror(root: &Path) -> (BareMirror, GitRunner, Config, String, String) {
    let (remote, base, head) = init_remote_with_tree(root);
    let remote_url = format!("file://{}", remote.display());
    let mut cfg = Config::test_defaults(root);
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
    .expect("ensure mirror");
    mirror.fetch_sha(&runner, &head).await.expect("fetch head");
    (mirror, runner, cfg, base, head)
}

#[tokio::test]
async fn list_tree_and_blob_reads_resolve_by_oid() {
    let root = tempdir("mirror-engine-tree");
    let (mirror, runner, _cfg, base, head) = setup_mirror(&root).await;

    let tree = mirror.list_tree(&runner, &head).await.expect("list tree");
    let paths: Vec<&str> = tree.iter().map(|e| e.path.as_str()).collect();
    assert!(paths.contains(&"main.txt"), "tree paths: {paths:?}");
    assert!(
        paths.contains(&"dir with space/a file.txt"),
        "tree paths: {paths:?}"
    );
    assert!(paths.contains(&".env"), "tree paths: {paths:?}");

    let main_entry = tree
        .iter()
        .find(|e| e.path == "main.txt")
        .expect("main entry");
    let bytes = mirror
        .read_blob(&runner, &main_entry.oid)
        .await
        .expect("read blob by oid");
    assert_eq!(
        String::from_utf8_lossy(&bytes),
        "hello world\nsecond line\nthird world line\nrun with -e flag\n"
    );

    // Symlink blob reads back its link text, never a followed file.
    let link_entry = tree
        .iter()
        .find(|e| e.path == "link-to-main")
        .expect("link entry");
    assert_eq!(link_entry.mode, "120000");
    let link_bytes = mirror
        .read_blob(&runner, &link_entry.oid)
        .await
        .expect("read symlink blob");
    assert_eq!(String::from_utf8_lossy(&link_bytes), "main.txt");

    // Path resolution goes through the listing (the deleted
    // read_blob_at_path helper re-listed per call; callers
    // resolve once via list_tree and read by OID).
    let spaced = mirror
        .list_tree(&runner, &head)
        .await
        .expect("list tree")
        .into_iter()
        .find(|e| e.path == "dir with space/a file.txt")
        .expect("spaced entry");
    let via_path = mirror
        .read_blob(&runner, &spaced.oid)
        .await
        .expect("read via oid");
    assert_eq!(String::from_utf8_lossy(&via_path), "world again\n");
    // Missing-path behaviour (R-m7, de-tautologised): the
    // listing is bound to the requested revision — main.txt's
    // oid differs base→head — and an absent blob OID errors
    // instead of fabricating content.
    let base_tree = mirror
        .list_tree(&runner, &base)
        .await
        .expect("list base tree");
    let base_main = base_tree
        .iter()
        .find(|e| e.path == "main.txt")
        .expect("base main entry");
    let head_main = tree
        .iter()
        .find(|e| e.path == "main.txt")
        .expect("head main entry");
    assert_ne!(
        base_main.oid, head_main.oid,
        "listing must be revision-bound"
    );
    assert!(
        mirror.read_blob(&runner, &"0".repeat(40)).await.is_err(),
        "absent blob OID must error, never fabricate content"
    );
}

#[tokio::test]
async fn grep_fixed_string_finds_hits_incl_spaced_paths() {
    let root = tempdir("mirror-engine-grep");
    let (mirror, runner, _cfg, _base, head) = setup_mirror(&root).await;

    let hits = mirror
        .grep(&runner, &head, "world", 100)
        .await
        .expect("grep world");
    assert_eq!(hits.len(), 3, "hits: {hits:?}");
    assert!(
        hits.iter()
            .any(|h| h.path == "dir with space/a file.txt" && h.line == 1),
        "hits: {hits:?}"
    );
    assert!(
        hits.iter()
            .any(|h| h.path == "main.txt" && h.line == 3 && h.text.contains("third world")),
        "hits: {hits:?}"
    );

    // Leading-dash pattern is data (after -e), not a flag.
    let none = mirror
        .grep(&runner, &head, "-e", 100)
        .await
        .expect("grep dash pattern");
    // Non-vacuous (T-M6): the fixture plants a real `-e` line.
    assert!(!none.is_empty(), "planted -e line must hit: {none:?}");
    assert!(none.iter().all(|h| h.text.contains("-e")), "hits: {none:?}");

    let empty = mirror
        .grep(&runner, &head, "", 100)
        .await
        .expect("grep empty");
    assert!(empty.is_empty());
}

#[tokio::test]
async fn grep_with_truncation_flags_and_drops_phantom_partial_hit() {
    let root = tempdir("mirror-engine-grep-truncated");
    let (mirror, runner, _cfg, _base, head) = setup_mirror(&root).await;

    // Cap inside the first record's text: the partial hit is
    // dropped, not served as a fragment.
    let (hits, truncated) = mirror
        .grep_with_truncation(&runner, &head, "cad57phantom", 100, 4096)
        .await
        .expect("grep tiny cap");
    assert!(truncated, "byte cap must flag");
    assert!(hits.is_empty(), "phantom hit must be dropped: {hits:?}");

    // Cap inside the second record's text: first hit complete.
    let (hits, truncated) = mirror
        .grep_with_truncation(&runner, &head, "cad57phantom", 100, 41_000)
        .await
        .expect("grep mid cap");
    assert!(truncated, "byte cap must flag");
    assert_eq!(hits.len(), 1, "hits: {hits:?}");
    assert_eq!(hits[0].path, "huge.txt");
    assert_eq!(hits[0].line, 1);
    assert!(
        hits[0].text.chars().count() > 40_000,
        "served hit must be the complete record, {} chars",
        hits[0].text.chars().count()
    );

    // Generous cap: all three complete hits, no flag.
    let (hits, truncated) = mirror
        .grep_with_truncation(&runner, &head, "cad57phantom", 100, 8 * 1024 * 1024)
        .await
        .expect("grep generous cap");
    assert!(!truncated);
    assert_eq!(hits.len(), 3, "hits: {hits:?}");
}

#[tokio::test]
async fn diff_names_and_diff_file_report_changed_paths_and_diffs() {
    let root = tempdir("mirror-engine-diff");
    let (mirror, runner, _cfg, base, head) = setup_mirror(&root).await;

    // diff_files was deleted (unbounded retention footgun):
    // callers compose names + per-file diffs, bounded by prep.
    let names = mirror
        .diff_names(&runner, &base, &head)
        .await
        .expect("diff names");
    let paths: Vec<&str> = names.iter().map(|n| n.path.as_str()).collect();
    assert!(paths.contains(&"main.txt"), "paths: {paths:?}");
    assert!(
        paths.contains(&"dir with space/a file.txt"),
        "paths: {paths:?}"
    );
    assert!(paths.contains(&".env"), "paths: {paths:?}");

    let main_diff = mirror
        .diff_file(&runner, &base, &head, "main.txt")
        .await
        .expect("main diff");
    let text = String::from_utf8_lossy(&main_diff);
    assert!(text.contains("+third world line"), "diff: {text}");
}

/// C5 argv-audit pin: a pattern with a leading dash is
/// searched as fixed-string literal text — the `-e` guard in
/// `BareMirror::grep` keeps git from parsing it as a flag.
#[tokio::test]
async fn grep_dash_leading_pattern_is_fixed_literal() {
    let root = tempdir("mirror-engine-grep-dash");
    let (mirror, runner, _cfg, _base, head) = setup_c5_mirror(&root).await;
    let hits = mirror
        .grep(&runner, &head, "-n", 10)
        .await
        .expect("grep -n literal");
    assert!(
        format!("{hits:?}").contains("-n"),
        "expected a literal -n hit: {hits:?}"
    );
}

/// C5 argv-audit pin: a path containing revision-syntax
/// characters (`:` and a glob `*`) diffs correctly — the
/// `:(literal)` pathspec in `BareMirror::diff_file` keeps git
/// from parsing it as `<rev>:<path>` or glob syntax.
#[tokio::test]
async fn diff_file_colon_glob_path_is_literal() {
    let root = tempdir("mirror-engine-diff-literal");
    let (mirror, runner, _cfg, base, head) = setup_c5_mirror(&root).await;
    let diff = mirror
        .diff_file(&runner, &base, &head, "a:b*.txt")
        .await
        .expect("literal diff");
    let text = String::from_utf8_lossy(&diff);
    assert!(text.contains("+second"), "diff: {text}");
}

fn init_c5_remote(root: &Path) -> (std::path::PathBuf, String, String) {
    let work = root.join("work-c5");
    std::fs::create_dir_all(&work).expect("mkdir work");
    run_command(
        Command::new("git")
            .current_dir(&work)
            .args(["init", "-q", "-b", "main"]),
    );
    std::fs::write(work.join("notes.txt"), "plain\n").expect("write notes base");
    std::fs::write(work.join("a:b*.txt"), "first\n").expect("write colon base");
    let base = commit_all(&work, "base");
    std::fs::write(work.join("notes.txt"), "use the -n flag here\n").expect("write notes head");
    std::fs::write(work.join("a:b*.txt"), "first\nsecond\n").expect("write colon head");
    let head = commit_all(&work, "head");
    let remote = root.join("remote-c5.git");
    run_command(Command::new("git").args([
        "clone",
        "--bare",
        "-q",
        &work.to_string_lossy(),
        &remote.to_string_lossy(),
    ]));
    (remote, base, head)
}

async fn setup_c5_mirror(root: &Path) -> (BareMirror, GitRunner, Config, String, String) {
    let (remote, base, head) = init_c5_remote(root);
    let remote_url = format!("file://{}", remote.display());
    let mut cfg = Config::test_defaults(root);
    cfg.repo_storage_root = root.join("repos-c5");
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
    .expect("ensure mirror");
    mirror.fetch_sha(&runner, &head).await.expect("fetch head");
    (mirror, runner, cfg, base, head)
}

/// Build a remote with a rich set of change shapes for batch-diff
/// parity testing. Returns `(remote_dir, base_sha, head_sha, paths)`
/// where `paths` lists every changed path in `base..head`.
fn init_batch_remote(root: &Path) -> (std::path::PathBuf, String, String, Vec<String>) {
    let work = root.join("work-batch");
    std::fs::create_dir_all(&work).expect("mkdir work");
    run_command(
        Command::new("git")
            .current_dir(&work)
            .args(["init", "-q", "-b", "main"]),
    );

    // Base commit: files that will be edited, deleted, renamed,
    // typechanged, mode-changed, or left unchanged.
    std::fs::write(work.join("edit.txt"), "line one\nline two\n").expect("write edit base");
    std::fs::write(work.join("delete_me.txt"), "gone\n").expect("write delete base");
    std::fs::write(work.join("rename_orig.txt"), "rename me\n").expect("write rename base");
    std::fs::write(work.join("typechange.txt"), "i will become a symlink\n")
        .expect("write tc base");
    std::fs::write(work.join("mode_only.txt"), "chmod me\n").expect("write mode base");
    std::fs::write(work.join("binary.dat"), b"\x00\x01\x02binary\x00").expect("write bin base");
    std::fs::write(work.join("unchanged.txt"), "stay same\n").expect("write unchanged");
    std::fs::write(work.join("empty_file.txt"), "").expect("write empty base");
    let spaced = work.join("dir with space");
    std::fs::create_dir_all(&spaced).expect("mkdir spaced");
    std::fs::write(spaced.join("spaced file.txt"), "spaced\n").expect("write spaced base");
    std::fs::write(work.join("a:b*.txt"), "colon glob\n").expect("write colon base");
    std::fs::write(work.join("quote\"back\\slash.txt"), "quoted\n").expect("write quote base");
    std::fs::write(work.join("caf\u{e9}.txt"), "unicode\n").expect("write unicode base");
    let base = commit_all(&work, "base");

    // Head commit: apply all change shapes.
    std::fs::write(
        work.join("edit.txt"),
        "line one\nline two\nline three added\n",
    )
    .expect("write edit head");
    std::fs::remove_file(work.join("delete_me.txt")).expect("delete file");
    run_command(Command::new("git").current_dir(&work).args([
        "mv",
        "rename_orig.txt",
        "rename_new.txt",
    ]));
    // Recreate at old path after rename (rename-with-recreate).
    std::fs::write(work.join("rename_orig.txt"), "recreated\n").expect("write recreate");
    std::fs::remove_file(work.join("typechange.txt")).expect("rm typechange");
    std::os::unix::fs::symlink("edit.txt", work.join("typechange.txt")).expect("symlink tc");
    let mut perms = std::fs::metadata(work.join("mode_only.txt"))
        .expect("meta")
        .permissions();
    use std::os::unix::fs::PermissionsExt;
    perms.set_mode(0o755);
    std::fs::set_permissions(work.join("mode_only.txt"), perms).expect("chmod");
    std::fs::write(work.join("binary.dat"), b"\x00\x01\x02\x03binary\x00\xff")
        .expect("write bin head");
    std::fs::write(work.join("empty_file.txt"), "now non-empty\n").expect("write empty head");
    std::fs::write(work.join("brand_new.txt"), "new file\n").expect("write new");
    std::fs::write(spaced.join("spaced file.txt"), "spaced\nchanged\n").expect("write spaced head");
    std::fs::write(work.join("a:b*.txt"), "colon glob\nchanged\n").expect("write colon head");
    std::fs::write(work.join("quote\"back\\slash.txt"), "quoted\nchanged\n")
        .expect("write quote head");
    std::fs::write(work.join("caf\u{e9}.txt"), "unicode\nchanged\n").expect("write unicode head");
    // A genuinely empty (0-byte) added file.
    std::fs::write(work.join("zero_byte.txt"), "").expect("write zero");
    let head = commit_all(&work, "head");

    let remote = root.join("remote-batch.git");
    run_command(Command::new("git").args([
        "clone",
        "--bare",
        "-q",
        &work.to_string_lossy(),
        &remote.to_string_lossy(),
    ]));

    let paths = vec![
        "edit.txt".to_string(),
        "delete_me.txt".to_string(),
        "rename_orig.txt".to_string(),
        "rename_new.txt".to_string(),
        "typechange.txt".to_string(),
        "mode_only.txt".to_string(),
        "binary.dat".to_string(),
        "unchanged.txt".to_string(),
        "empty_file.txt".to_string(),
        "dir with space/spaced file.txt".to_string(),
        "a:b*.txt".to_string(),
        "quote\"back\\slash.txt".to_string(),
        "caf\u{e9}.txt".to_string(),
        "brand_new.txt".to_string(),
        "zero_byte.txt".to_string(),
    ];
    (remote, base, head, paths)
}

async fn setup_batch_mirror(
    root: &Path,
) -> (BareMirror, GitRunner, Config, String, String, Vec<String>) {
    let (remote, base, head, paths) = init_batch_remote(root);
    let remote_url = format!("file://{}", remote.display());
    let mut cfg = Config::test_defaults(root);
    cfg.repo_storage_root = root.join("repos-batch");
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
    .expect("ensure mirror");
    mirror.fetch_sha(&runner, &head).await.expect("fetch head");
    (mirror, runner, cfg, base, head, paths)
}

#[tokio::test]
async fn diff_files_batch_matches_diff_file_byte_for_byte() {
    let root = tempdir("mirror-engine-batch-parity");
    let (mirror, runner, _cfg, base, head, paths) = setup_batch_mirror(&root).await;

    let path_refs: Vec<&str> = paths.iter().map(|s| s.as_str()).collect();
    let batch = mirror
        .diff_files_batch(&runner, &base, &head, &path_refs, None)
        .await
        .expect("batch diff");

    assert_eq!(batch.len(), paths.len(), "one result per input path");

    for (i, path) in paths.iter().enumerate() {
        let single = mirror
            .diff_file(&runner, &base, &head, path)
            .await
            .unwrap_or_else(|e| panic!("diff_file {path}: {e}"));
        assert_eq!(
            batch[i],
            single,
            "byte parity for {path:?}:\nbatch: {:?}\nsingle: {:?}",
            String::from_utf8_lossy(&batch[i]),
            String::from_utf8_lossy(&single),
        );
    }
}

#[tokio::test]
async fn diff_files_batch_capped_bisects_on_truncation_with_exact_parity() {
    let root = tempdir("mirror-engine-batch-bisect");
    let work = root.join("work-bisect");
    std::fs::create_dir_all(&work).expect("mkdir work");
    run_command(
        Command::new("git")
            .current_dir(&work)
            .args(["init", "-q", "-b", "main"]),
    );
    std::fs::write(work.join("small_a.txt"), "a\n").expect("write small_a base");
    std::fs::write(work.join("small_b.txt"), "b\n").expect("write small_b base");
    let base = commit_all(&work, "base");
    std::fs::write(work.join("small_a.txt"), "a\nchanged\n").expect("write small_a head");
    // big_60k: a diff well over the 512-byte cap.
    let mut big = String::new();
    for i in 0..2000 {
        big.push_str(&format!("big line {i} with padding padding padding\n"));
    }
    std::fs::write(work.join("big_60k.txt"), &big).expect("write big");
    std::fs::write(work.join("small_b.txt"), "b\nchanged\n").expect("write small_b head");
    let head = commit_all(&work, "head");

    let remote = root.join("remote-bisect.git");
    run_command(Command::new("git").args([
        "clone",
        "--bare",
        "-q",
        &work.to_string_lossy(),
        &remote.to_string_lossy(),
    ]));
    let remote_url = format!("file://{}", remote.display());
    let mut cfg = Config::test_defaults(&root);
    cfg.repo_storage_root = root.join("repos-bisect");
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
    .expect("ensure mirror");
    mirror.fetch_sha(&runner, &head).await.expect("fetch head");

    let paths: Vec<&str> = vec!["small_a.txt", "big_60k.txt", "small_b.txt"];
    // Tiny cap forces bisection: the combined output exceeds 512 bytes.
    let batch = mirror
        .diff_files_batch_capped(&runner, &base, &head, &paths, 512, None, None)
        .await
        .expect("capped batch diff");

    assert_eq!(batch.len(), 3);
    for (i, path) in paths.iter().enumerate() {
        let single = mirror
            .diff_file(&runner, &base, &head, path)
            .await
            .unwrap_or_else(|e| panic!("diff_file {path}: {e}"));
        assert_eq!(batch[i], single, "byte parity after bisection for {path:?}");
    }
}

#[tokio::test]
async fn diff_files_batch_capped_respects_max_total_bytes_and_cancel() {
    let root = tempdir("mirror-engine-batch-budget");
    let (mirror, runner, _cfg, base, head, paths) = setup_batch_mirror(&root).await;
    let path_refs: Vec<&str> = paths.iter().map(|s| s.as_str()).collect();

    // max_total_bytes = 0: nothing is accumulated, all results empty.
    let batch = mirror
        .diff_files_batch_capped(
            &runner,
            &base,
            &head,
            &path_refs,
            16 * 1024 * 1024,
            Some(0),
            None,
        )
        .await
        .expect("zero-budget batch");
    assert_eq!(batch.len(), paths.len());
    for (i, path) in paths.iter().enumerate() {
        assert!(
            batch[i].is_empty(),
            "path {path} should be empty under zero budget, got {} bytes",
            batch[i].len()
        );
    }

    // Cancelled token: returns Err(Cancelled).
    let token = tokio_util::sync::CancellationToken::new();
    token.cancel();
    let err = mirror
        .diff_files_batch(&runner, &base, &head, &path_refs, Some(&token))
        .await
        .expect_err("cancelled batch must error");
    assert!(
        matches!(err, caduceus::error::CaduceusError::Cancelled),
        "expected Cancelled, got: {err:?}"
    );

    // Cancelled token with max_total_bytes = Some(0): cancel wins over
    // budget exhaustion, returning Err(Cancelled) rather than Ok.
    let token = tokio_util::sync::CancellationToken::new();
    token.cancel();
    let err = mirror
        .diff_files_batch_capped(
            &runner,
            &base,
            &head,
            &path_refs,
            16 * 1024 * 1024,
            Some(0),
            Some(&token),
        )
        .await
        .expect_err("cancelled + zero budget must error with Cancelled");
    assert!(
        matches!(err, caduceus::error::CaduceusError::Cancelled),
        "expected Cancelled, got: {err:?}"
    );

    // Non-zero max_total_bytes cutting off mid-chunk: batched (large
    // cap) and bisected (tiny cap) paths must return identical results.
    // Pick a budget that lands partway through the first few files.
    let mid_budget = 2000usize;
    let batched = mirror
        .diff_files_batch_capped(
            &runner,
            &base,
            &head,
            &path_refs,
            16 * 1024 * 1024,
            Some(mid_budget),
            None,
        )
        .await
        .expect("mid-budget batched");
    let bisected = mirror
        .diff_files_batch_capped(
            &runner,
            &base,
            &head,
            &path_refs,
            128,
            Some(mid_budget),
            None,
        )
        .await
        .expect("mid-budget bisected");
    assert_eq!(
        batched, bisected,
        "batched and bisected must agree under mid-chunk budget cutoff"
    );
    // At least one file must have been cut off (empty) by the budget.
    assert!(
        batched.iter().any(|b| b.is_empty()),
        "mid-chunk budget should leave some files empty"
    );
    // At least one file must have been fetched (non-empty) before cutoff.
    assert!(
        batched.iter().any(|b| !b.is_empty()),
        "mid-chunk budget should still fetch some files"
    );

    // Duplicate paths: results are projected back to input order.
    let dup_paths: Vec<&str> = vec!["edit.txt", "binary.dat", "edit.txt"];
    let batch = mirror
        .diff_files_batch(&runner, &base, &head, &dup_paths, None)
        .await
        .expect("dup batch");
    assert_eq!(batch.len(), 3);
    assert_eq!(
        batch[0], batch[2],
        "duplicate paths yield identical results"
    );
    let single_edit = mirror
        .diff_file(&runner, &base, &head, "edit.txt")
        .await
        .expect("single edit");
    assert_eq!(batch[0], single_edit);
}
