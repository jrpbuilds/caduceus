//! RepoTools tests: path safety, secret denial,
//! caps, symlink handling, search/list/diff over a real mirror.

use caduceus::config::Config;
use caduceus::repo::mirror::BareMirror;
use caduceus::review::engine::tools::{
    ReadLinesError, RepoTools, SpanReadFailure, DEFAULT_SEARCH_CONTEXT_LINES, MAX_READ_FILE_BYTES,
    MAX_SEARCH_CONTEXT_LINES, MAX_SEARCH_OUTPUT_BYTES,
};
use caduceus::worktree::GitRunner;
#[path = "../fixtures/mod.rs"]
mod fixtures;
#[path = "../fixtures/git_commit.rs"]
pub mod git_commit;

use fixtures::tempdir;
use git_commit::{commit_all, run_command};
use std::path::Path;
use std::process::Command;

/// `(remote_dir, base_sha, head_sha)` with src/main.rs, a symlink,
/// a spaced path, a `.env`, and `.env.example`.
fn init_remote(root: &Path) -> (std::path::PathBuf, String, String) {
    let work = root.join("work");
    std::fs::create_dir_all(work.join("src")).expect("mkdir src");
    run_command(
        Command::new("git")
            .current_dir(&work)
            .args(["init", "-q", "-b", "main"]),
    );
    std::fs::write(work.join("src/main.rs"), "fn main() {}\n").expect("write main");
    // Token-named file present unchanged at base and head, so
    // file_diff exercises its no-diff notice on a
    // credential-shaped path (scan disposition).
    std::fs::write(
        work.join("sk-1234567890abcdef.txt"),
        "plain listing canary\n",
    )
    .expect("write token-named base file");
    let base = commit_all(&work, "base");

    std::fs::write(
        work.join("src/main.rs"),
        "fn main() {\n    println!(\"world\");\n}\n",
    )
    .expect("rewrite main");
    std::os::unix::fs::symlink("src/main.rs", work.join("link.rs")).expect("symlink");
    std::fs::create_dir_all(work.join("dir with space")).expect("mkdir spaced");
    std::fs::write(work.join("dir with space/a file.txt"), "world again\n").expect("write spaced");
    std::fs::write(work.join(".env"), "API_KEY=supersecretvalue\n").expect("write env");
    std::fs::write(work.join(".env.example"), "API_KEY=\n").expect("write env example");
    std::fs::write(
        work.join("notes.txt"),
        "example config notes\n\
         token one sk-1234567890abcdef end\n\
         token two ghp_1234567890abcdef end\n\
         token three AKIA1234567890ABCDEF end\n\
         auth line Bearer abcdefgh12345678 end\n\
         plain prose line stays visible\n\
         -----BEGIN PRIVATE KEY-----MIISECRETLINE-----END PRIVATE KEY-----trailing\n",
    )
    .expect("write notes");
    // Credential-shaped filename: the list_files path-masking
    // canary. Content stays innocent so content-keyed
    // pins (search sweeps, read caps) are unaffected.
    std::fs::write(
        work.join("sk-1234567890abcdef.txt"),
        "plain listing canary\n",
    )
    .expect("write token-named file");
    // Multi-line credential shape (Bearer token split across
    // lines 1-2): read_file masking must preserve the source
    // line numbering of following lines (scan disposition).
    std::fs::write(
        work.join("split-credential.txt"),
        "Authorization: Bearer\nabcdefgh12345678\nafter\n",
    )
    .expect("write split credential");
    // Multi-line PEM: a window that skips the BEGIN marker
    // must still mask the body (full-blob redaction).
    std::fs::write(
        work.join("split-pem.txt"),
        "-----BEGIN PRIVATE KEY-----\nMIISECRETBODYLINE\n-----END PRIVATE KEY-----\nafter-pem\n",
    )
    .expect("write split pem");
    let bulk: String = (1..=101)
        .map(|i| {
            if i == 51 {
                "bulkline sk-1234567890abcdef\n".to_string()
            } else {
                format!("bulkline {i}\n")
            }
        })
        .collect();
    std::fs::write(work.join("bulk.txt"), bulk).expect("write bulk");
    // Marker fixtures (root level, unique strings): each
    // file isolates one read_file cap combination.
    let many_lines: String = (1..=2000).map(|i| format!("cad57-many-{i:04}\n")).collect();
    std::fs::write(work.join("many-lines.txt"), many_lines).expect("write many-lines");
    let long_lines: String = (1..=500)
        .map(|i| format!("cad57-long-{i:04}-{}\n", "x".repeat(385)))
        .collect();
    std::fs::write(work.join("long-lines.txt"), long_lines).expect("write long-lines");
    let both_caps: String = (1..=1000)
        .map(|i| format!("cad57-both-{i:04}-{}\n", "y".repeat(84)))
        .collect();
    std::fs::write(work.join("both-caps.txt"), both_caps).expect("write both-caps");
    let exact_64k: String = (1..=8).map(|_| format!("{}\n", "z".repeat(8191))).collect();
    std::fs::write(work.join("exact-64k.txt"), exact_64k).expect("write exact-64k");
    let exact_400: String = (1..=400).map(|i| format!("cad57-exact-{i:04}\n")).collect();
    std::fs::write(work.join("exact-400.txt"), exact_400).expect("write exact-400");
    // Search-completeness fixtures (root level, unique
    // needles): exactly-100 hits (complete), 101 hits, exactly-100
    // hits inside a secret path, one >300-char hit line with the
    // needle past the serve cap, and three ~40 KiB hit lines for
    // the byte-cap seam.
    let century: String = (1..=100)
        .map(|i| format!("cad57-century-{i:03}\n"))
        .collect();
    std::fs::write(work.join("century.txt"), century).expect("write century");
    let century_plus: String = (1..=101)
        .map(|i| format!("cad57-centuryplus-{i:03}\n"))
        .collect();
    std::fs::write(work.join("century-plus.txt"), century_plus).expect("write century-plus");
    let secret_century: String = (1..=100)
        .map(|i| format!("cad57-secretcentury-{i:03}\n"))
        .collect();
    std::fs::write(work.join(".env.cad57"), secret_century).expect("write secret century");
    let secret_overflow: String = (1..=101)
        .map(|i| format!("cad57-secretoverflow-{i:03}\n"))
        .collect();
    std::fs::write(work.join("prod.env"), secret_overflow).expect("write secret overflow");
    std::fs::write(
        work.join("visible-overflow.txt"),
        "cad57-secretoverflow-vis\n",
    )
    .expect("write visible overflow");
    std::fs::write(
        work.join("long-hit.txt"),
        format!("{} cad57longneedle\n", "x".repeat(350)),
    )
    .expect("write long-hit");
    let huge_hits: String = (1..=3)
        .map(|_| format!("cad57huge {}\n", "y".repeat(40_000)))
        .collect();
    std::fs::write(work.join("huge-hits.txt"), huge_hits).expect("write huge-hits");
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

async fn setup_tools_full(root: &Path) -> (RepoTools, BareMirror, GitRunner, String, String) {
    let (remote, base, head) = init_remote(root);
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
    let tools = RepoTools::new(mirror.clone(), runner.clone(), &base, &head)
        .await
        .expect("repo tools");
    (tools, mirror, runner, base, head)
}

async fn setup_tools(root: &Path) -> (RepoTools, String, String) {
    let (tools, _mirror, _runner, base, head) = setup_tools_full(root).await;
    (tools, base, head)
}

#[tokio::test]
async fn read_file_numbers_lines_and_reads_symlink_blob_text() {
    let root = tempdir("tools-read");
    let (tools, _base, _head) = setup_tools(&root).await;

    let result = tools.read_file("src/main.rs").await.expect("read main");
    assert!(
        result.text.contains("1| fn main() {"),
        "text: {}",
        result.text
    );
    assert!(result.text.contains("2|"), "text: {}", result.text);
    assert!(!result.truncated);

    let link = tools.read_file("link.rs").await.expect("read symlink");
    assert!(
        link.text.contains("src/main.rs"),
        "link text: {}",
        link.text
    );

    let spaced = tools
        .read_file("dir with space/a file.txt")
        .await
        .expect("read spaced path");
    assert!(spaced.text.contains("world again"), "text: {}", spaced.text);

    tools
        .read_file("src/missing.rs")
        .await
        .expect_err("missing file must error");
}

#[tokio::test]
async fn read_file_marker_names_the_cap_that_binds() {
    let root = tempdir("tools-marker");
    let (tools, _base, _head) = setup_tools(&root).await;

    // 2000 tiny lines, ~32 KiB: only the line cap binds.
    let lines = tools.read_file("many-lines.txt").await.expect("many lines");
    assert!(lines.truncated, "line-cap truncation must flag");
    assert!(
        lines.text.ends_with("[truncated at 400 lines]\n"),
        "line-only marker must name the line cap"
    );
    assert!(
        !lines.text.contains("[truncated at 64 KiB]"),
        "line-only marker must not claim the byte cap"
    );

    // 1000 lines of ~100 bytes: the 400-line cap binds first (~40 KiB),
    // before the 64 KiB byte cap. Combined marker is reserved for a
    // window that hits both limits in one call.
    let both = tools.read_file("both-caps.txt").await.expect("both caps");
    assert!(both.truncated, "line-cap truncation must flag");
    assert!(
        both.text.ends_with("[truncated at 400 lines]\n"),
        "400-line cap binds before 64 KiB on this fixture: {}",
        both.text
    );

    // Window semantics ("within the byte cap"): 500 long lines
    // exceed 400 lines in total, but the 64 KiB window holds only
    // ~163 of them, so the byte cap alone binds.
    let windowed = tools.read_file("long-lines.txt").await.expect("long lines");
    assert!(windowed.truncated, "byte-cap truncation must flag");
    assert!(
        windowed.text.ends_with("[truncated at 64 KiB]\n"),
        "window line count is under the cap: byte-only marker"
    );
    assert!(
        !windowed.text.contains("400 lines"),
        "total line count must not trigger the combined marker"
    );
}

#[tokio::test]
async fn read_file_exact_caps_are_not_truncated() {
    let root = tempdir("tools-marker-exact");
    let (tools, _base, _head) = setup_tools(&root).await;

    let exact_bytes = tools
        .read_file("exact-64k.txt")
        .await
        .expect("exact 64 KiB");
    assert!(!exact_bytes.truncated, "exactly 64 KiB is not byte-capped");
    assert!(
        !exact_bytes.text.contains("[truncated at"),
        "no marker at the exact byte cap"
    );

    let exact_lines = tools
        .read_file("exact-400.txt")
        .await
        .expect("exact 400 lines");
    assert!(
        !exact_lines.truncated,
        "exactly 400 lines is not line-capped"
    );
    assert!(
        !exact_lines.text.contains("[truncated at"),
        "no marker at the exact line cap"
    );
}

#[tokio::test]
async fn path_safety_rejects_traversal_and_secret_files() {
    let root = tempdir("tools-path");
    let (tools, _base, _head) = setup_tools(&root).await;

    for bad in [
        "../etc/passwd",
        "/etc/passwd",
        "./src/main.rs",
        "src/../src/main.rs",
        "-rf",
        ".git/config",
        "src\\main.rs",
        "",
    ] {
        let err = tools
            .read_file(bad)
            .await
            .expect_err("unsafe path must be rejected");
        assert!(
            err.to_string().contains("rejected path"),
            "path {bad:?}: {err}"
        );
    }

    let denied_err = tools.read_file(".env").await.expect_err("secret denied");
    assert!(
        denied_err.to_string().contains("secret files"),
        "err: {denied_err}"
    );

    // .env.example remains readable.
    let example = tools
        .read_file(".env.example")
        .await
        .expect("env example readable");
    assert!(example.text.contains("API_KEY="), "text: {}", example.text);
}

#[tokio::test]
async fn list_files_filters_secrets_and_prefix() {
    let root = tempdir("tools-list");
    let (tools, _base, _head) = setup_tools(&root).await;

    let all = tools.list_files(None).expect("list all");
    assert!(all.text.contains("src/main.rs"), "text: {}", all.text);
    assert!(!all.text.contains(".env\n"), "secret listed: {}", all.text);
    assert!(all.text.contains(".env.example"), "text: {}", all.text);

    let under_src = tools.list_files(Some("src/")).expect("list src");
    assert_eq!(under_src.text, "src/main.rs");

    tools
        .list_files(Some("../"))
        .expect_err("unsafe prefix must error");
}

#[tokio::test]
async fn list_files_redacts_credential_shaped_paths() {
    let root = tempdir("tools-list-redact");
    let (tools, _base, _head) = setup_tools(&root).await;

    // The fixture tree carries a credential-shaped filename
    // (sk-….txt): listing must mask the shape, mirroring the
    // publication-side path redactor.
    let all = tools.list_files(None).expect("list all");
    assert!(
        !all.text.contains("sk-1234567890abcdef"),
        "credential-shaped path leaked: {}",
        all.text
    );
    assert!(
        all.text.contains("«redacted»"),
        "redaction marker missing: {}",
        all.text
    );
    // Ordinary paths survive untouched.
    assert!(all.text.contains("src/main.rs"), "text: {}", all.text);
}

#[tokio::test]
async fn search_and_file_diff_mask_credential_shaped_paths() {
    let root = tempdir("tools-path-redact");
    let (tools, _base, _head) = setup_tools(&root).await;

    // The token-named fixture file is unchanged between base
    // and head: search serves its hit prefix and file_diff its
    // no-diff notice — both must mask the credential-shaped
    // path, matching list_files (scan disposition).
    let hits = tools
        .search("plain listing canary")
        .await
        .expect("search token-named file");
    assert!(
        hits.text.contains("«redacted».txt:1: plain listing canary"),
        "search hit prefix unmasked: {}",
        hits.text
    );
    assert!(
        !hits.text.contains("sk-1234567890abcdef"),
        "credential-shaped path leaked via search: {}",
        hits.text
    );

    let diff = tools
        .file_diff("sk-1234567890abcdef.txt")
        .await
        .expect("file_diff token-named file");
    assert_eq!(
        diff.text, "[no diff for «redacted».txt between merge base and head]",
        "file_diff no-diff path unmasked: {}",
        diff.text
    );
}

#[tokio::test]
async fn search_finds_hits_and_never_returns_secret_files() {
    let root = tempdir("tools-search");
    let (tools, _base, _head) = setup_tools(&root).await;

    let hits = tools.search("world").await.expect("search world");
    assert!(hits.text.contains("src/main.rs:2:"), "text: {}", hits.text);
    assert!(
        hits.text.contains("dir with space/a file.txt:1:"),
        "text: {}",
        hits.text
    );

    // The key value lives only in .env: no hit may surface it.
    let denied_hits = tools
        .search("supersecretvalue")
        .await
        .expect("search secret");
    assert!(
        !denied_hits.text.contains("supersecretvalue"),
        "text: {}",
        denied_hits.text
    );
    assert!(
        !denied_hits.text.contains(".env:"),
        "text: {}",
        denied_hits.text
    );

    tools
        .search("")
        .await
        .expect_err("empty pattern must error");
}

#[tokio::test]
async fn search_exactly_100_hits_is_not_truncated() {
    let root = tempdir("tools-search-century");
    let (tools, _base, _head) = setup_tools(&root).await;

    let hits = tools
        .search_scoped("cad57-century-", None, 0)
        .await
        .expect("search century");
    assert!(!hits.truncated, "exactly-100 complete hits must not flag");
    assert_eq!(hits.text.lines().count(), 100, "text: {}", hits.text);
}

#[tokio::test]
async fn search_101_hits_flags_and_serves_100() {
    let root = tempdir("tools-search-centuryplus");
    let (tools, _base, _head) = setup_tools(&root).await;

    let hits = tools
        .search_scoped("cad57-centuryplus-", None, 0)
        .await
        .expect("search centuryplus");
    assert!(hits.truncated, "101 raw hits must flag");
    assert_eq!(hits.text.lines().count(), 100, "text: {}", hits.text);
    assert!(hits.text.contains("cad57-centuryplus-100"));
    assert!(
        !hits.text.contains("cad57-centuryplus-101"),
        "sentinel hit must not be served"
    );
}

#[tokio::test]
async fn search_secret_complete_100_is_not_truncated() {
    let root = tempdir("tools-search-secret-century");
    let (tools, _base, _head) = setup_tools(&root).await;

    // All 100 raw hits live in a secret path: the search is
    // complete; hits are withheld by policy, not truncation.
    let hits = tools
        .search("cad57-secretcentury-")
        .await
        .expect("search secret century");
    assert!(hits.text.is_empty(), "text: {}", hits.text);
    assert!(!hits.truncated, "secret-complete search must not flag");
}

#[tokio::test]
async fn search_truncation_computed_after_secret_path_filtering() {
    let root = tempdir("tools-search-secret-overflow");
    let (tools, _base, _head) = setup_tools(&root).await;

    // 101 hits in prod.env (secret) + 1 visible hit in visible-overflow.txt:
    // raw hits > 100, but post-filter visible hits <= 100 so truncated must stay false
    // (no 1-bit oracle leaking secret-file hits) and prod.env must never appear.
    let hits = tools
        .search("cad57-secretoverflow-")
        .await
        .expect("search secret overflow");
    assert!(
        !hits.text.contains("prod.env"),
        "secret file leaked: {}",
        hits.text
    );
    assert!(
        !hits.truncated,
        "secret-file hits must not trigger truncation oracle"
    );
}

#[tokio::test]
async fn search_long_hit_flags_truncated() {
    let root = tempdir("tools-search-long-hit");
    let (tools, _base, _head) = setup_tools(&root).await;

    // The needle sits past char 300 of a 368-char hit line: served
    // text is the 300-char prefix (no needle), but the flag must
    // report the per-hit cap (S2b, flag-only).
    let hits = tools
        .search_scoped("cad57longneedle", None, 0)
        .await
        .expect("search long hit");
    assert!(hits.truncated, "a >300-char hit must flag");
    assert!(
        !hits.text.contains("cad57longneedle"),
        "needle past the serve cap must not appear: {}",
        hits.text
    );
    let served = hits.text.trim_end_matches('\n');
    let text_part = served
        .split_once(": ")
        .map(|(_, text)| text)
        .expect("hit line shape");
    assert_eq!(text_part.chars().count(), 300, "served: {text_part:?}");
}

#[tokio::test]
async fn search_byte_capped_grep_flags_truncated() {
    let root = tempdir("tools-search-byte-cap");
    let (tools, _base, _head) = setup_tools(&root).await;

    // Three ~40 KiB hit lines under a 4 KiB cap: the byte cap
    // binds mid-record with far fewer than 100 hits — the flag
    // must report it and no fragment hit may be served.
    let hits = tools
        .search_with_grep_output_cap("cad57huge", 4096)
        .await
        .expect("search huge capped");
    assert!(hits.truncated, "byte-capped grep must flag");
    assert!(hits.text.is_empty(), "text: {}", hits.text);
}

#[tokio::test]
async fn search_redacts_token_shapes_in_served_hits() {
    let root = tempdir("tools-search-redact");
    let (tools, _base, _head) = setup_tools(&root).await;

    // One fixed-string pattern sweeping three canary shapes at once:
    // sk-…, ghp_…, and AKIA… all contain "1234567890".
    let hits = tools.search("1234567890").await.expect("search canaries");
    assert!(
        hits.text.contains("notes.txt:"),
        "served hits missing notes.txt"
    );
    for secret in [
        "sk-1234567890abcdef",
        "ghp_1234567890abcdef",
        "AKIA1234567890ABCDEF",
    ] {
        assert!(!hits.text.contains(secret), "canary leaked in served hits");
    }
    assert!(
        hits.text.contains("«redacted»"),
        "redaction marker missing in served hits"
    );

    let bearer = tools.search("Bearer").await.expect("search bearer");
    assert!(
        !bearer.text.contains("abcdefgh12345678"),
        "bearer token leaked in served hits"
    );

    // Ordinary prose survives redaction untouched.
    let prose = tools.search("plain prose").await.expect("search prose");
    assert!(
        prose.text.contains("plain prose line stays visible"),
        "prose line missing from served hits"
    );
}

#[tokio::test]
async fn search_redacts_canary_when_truncated() {
    let root = tempdir("tools-search-trunc");
    let (tools, _base, _head) = setup_tools(&root).await;

    // bulk.txt carries 101 matching lines; the cap is 100 hits.
    let hits = tools.search("bulkline").await.expect("search bulk");
    assert!(hits.truncated, "expected truncated hit set");
    assert!(
        !hits.text.contains("sk-1234567890abcdef"),
        "canary leaked under truncation"
    );
    assert!(
        hits.text.contains("«redacted»"),
        "redaction marker missing under truncation"
    );
}

#[tokio::test]
async fn search_redacts_single_line_pem_hits() {
    let root = tempdir("tools-search-pem");
    let (tools, _base, _head) = setup_tools(&root).await;

    // BEGIN-present single-line PEM in a
    // search hit — body and trailing content redacted at serving site.
    // A bare body line with no BEGIN context is NOT promised here
    // (crit.2/E4 family); this pin uses the BEGIN-present shape only.
    let hits = tools.search("MIISECRETLINE").await.expect("search pem");
    assert!(
        !hits.text.contains("MIISECRETLINE"),
        "pem body leaked in served hits"
    );
    assert!(
        !hits.text.contains("trailing"),
        "pem trailing leaked in served hits"
    );
}

#[tokio::test]
async fn read_file_redacts_credential_patterns() {
    let root = tempdir("tools-read-redact");
    let (tools, _base, _head) = setup_tools(&root).await;

    // notes.txt carries the same canary shapes the search pins
    // sweep (sk-…, ghp_…, AKIA…, Bearer token, single-line PEM):
    // read_file must mask them identically before serving.
    let served = tools.read_file("notes.txt").await.expect("read notes");
    for canary in [
        "sk-1234567890abcdef",
        "ghp_1234567890abcdef",
        "AKIA1234567890ABCDEF",
        "abcdefgh12345678",
        "MIISECRETLINE",
        "trailing",
    ] {
        assert!(
            !served.text.contains(canary),
            "canary leaked via read_file: {canary}"
        );
    }
    assert!(
        served.text.contains("«redacted»"),
        "redaction marker missing: {}",
        served.text
    );
    // Ordinary prose and line numbering survive masking.
    assert!(
        served.text.contains("plain prose line stays visible"),
        "prose missing: {}",
        served.text
    );
    assert!(
        served.text.contains("1| example config notes"),
        "numbering missing: {}",
        served.text
    );

    // The bulk window (101 lines, canary mid-file) is masked too.
    let bulk = tools.read_file("bulk.txt").await.expect("read bulk");
    assert!(
        !bulk.text.contains("sk-1234567890abcdef"),
        "canary leaked from bulk window"
    );
    assert!(
        bulk.text.contains("«redacted»"),
        "redaction marker missing in bulk window"
    );

    // Multi-line credential shape: the match spans lines 1-2
    // (Bearer + token on the next line); masking must preserve
    // source line numbering for following lines.
    let split = tools
        .read_file("split-credential.txt")
        .await
        .expect("read split");
    assert!(
        !split.text.contains("abcdefgh12345678"),
        "split credential leaked: {}",
        split.text
    );
    assert!(
        split.text.contains("3| after"),
        "line numbers shifted after multi-line match: {}",
        split.text
    );
}

#[tokio::test]
async fn file_diff_shows_added_lines_and_denies_secrets() {
    let root = tempdir("tools-diff");
    let (tools, _base, _head) = setup_tools(&root).await;

    let diff = tools.file_diff("src/main.rs").await.expect("diff main");
    assert!(
        diff.text.contains("+    println!(\"world\");"),
        "diff: {}",
        diff.text
    );

    let unchanged = tools
        .file_diff("dir with space/a file.txt")
        .await
        .expect("diff is for an added file");
    assert!(
        unchanged.text.contains("+world again"),
        "diff: {}",
        unchanged.text
    );

    tools
        .file_diff(".env")
        .await
        .expect_err("secret diff must be denied");
}

/// T-M6: a genuinely unchanged file (diff head..head) yields the
/// explicit no-diff marker, not empty text.
#[tokio::test]
async fn file_diff_unchanged_file_reports_no_diff() {
    let root = tempdir("tools-diff-unchanged");
    let (_tools, mirror, runner, _base, head) = setup_tools_full(&root).await;
    let same = RepoTools::new(mirror, runner, &head, &head)
        .await
        .expect("head..head tools");
    let diff = same
        .file_diff("src/main.rs")
        .await
        .expect("unchanged diff resolves");
    assert!(
        diff.text.contains("[no diff for src/main.rs"),
        "unchanged marker: {}",
        diff.text
    );
    assert!(!diff.truncated);
}

#[tokio::test]
async fn read_lines_slices_for_evidence_resolution() {
    let root = tempdir("tools-lines");
    let (tools, _base, _head) = setup_tools(&root).await;

    let (slice, total) = tools.read_lines("src/main.rs", 2, 2).await.expect("lines");
    assert_eq!(total, 3);
    assert_eq!(slice.len(), 1);
    assert!(slice[0].contains("println!"), "slice: {slice:?}");

    let (clamped, _total) = tools
        .read_lines("src/main.rs", 2, 99)
        .await
        .expect("clamped");
    assert_eq!(clamped.len(), 2);
}

/// Regression: pathspec magic/glob never reaches git; the
/// `.env` hunks stay out of the prompt.
#[tokio::test]
async fn file_diff_rejects_pathspec_magic() {
    let root = tempdir("tools-pathspec");
    let (tools, _base, _head) = setup_tools(&root).await;
    for evil in ["*", ".e*", ":(exclude)*", "src/*.rs", "?.env"] {
        let result = tools.file_diff(evil).await;
        assert!(
            result.is_err(),
            "file_diff({evil:?}) must be rejected, got Ok"
        );
    }
    // The literal secret path is still denied by name.
    assert!(tools.file_diff(".env").await.is_err());
}

/// M1 regression: read_lines validates exactly like read_file.
#[tokio::test]
async fn read_lines_rejects_secret_and_bad_ranges() {
    let root = tempdir("tools-readlines-guard");
    let (tools, _base, _head) = setup_tools(&root).await;
    assert!(tools.read_lines(".env", 1, 1).await.is_err());
    assert!(tools.read_lines("src/main.rs", 0, 1).await.is_err());
    assert!(tools.read_lines("src/main.rs", 3, 2).await.is_err());
    assert!(tools.read_lines("../outside.rs", 1, 1).await.is_err());
}

/// Leg classification: `read_lines` failures carry the
/// typed leg that rejected the read (never message text),
/// and `BlobError` retains its payload at this layer only —
/// the closed `span_read_failure` tag is all capture ever
/// sees. The direct-secret name is pinned to the
/// `validate_path` leg (`InvalidPath`) below; the
/// renamed-secret leg is pinned in the renamed-source test above.
#[tokio::test]
async fn read_lines_classifies_failures_by_leg() {
    let root = tempdir("tools-readlines-legs");
    let (tools, _base, _head) = setup_tools(&root).await;

    let invalid_path = tools
        .read_lines("../outside.rs", 1, 1)
        .await
        .expect_err("traversal must deny");
    assert!(matches!(invalid_path, ReadLinesError::InvalidPath));
    assert_eq!(
        invalid_path.span_read_failure(),
        SpanReadFailure::InvalidPath
    );

    let direct_env_denial = tools
        .read_lines(".env", 1, 1)
        .await
        .expect_err("direct secret must deny");
    assert!(
        matches!(direct_env_denial, ReadLinesError::InvalidPath),
        "direct-secret leg classified InvalidPath: {direct_env_denial:?}"
    );
    assert_eq!(
        direct_env_denial.span_read_failure(),
        SpanReadFailure::InvalidPath
    );

    for (start, end) in [(0, 1), (3, 2)] {
        let invalid_range = tools
            .read_lines("src/main.rs", start, end)
            .await
            .expect_err("bad range must deny");
        assert!(
            matches!(invalid_range, ReadLinesError::InvalidRange),
            "range {start}..={end} classified InvalidRange"
        );
        assert_eq!(
            invalid_range.span_read_failure(),
            SpanReadFailure::InvalidRange
        );
    }

    let blob_err = tools
        .read_lines("src/missing.rs", 1, 1)
        .await
        .expect_err("absent path must fail at the blob leg");
    assert!(
        matches!(&blob_err, ReadLinesError::BlobError(payload) if payload.to_string().contains("no such file at head")),
        "blob payload retained in-process only: {blob_err:?}"
    );
    assert_eq!(blob_err.span_read_failure(), SpanReadFailure::BlobError);
}

/// Byte-identical serve: the blob cache retains
/// interleaved paths (verifier evidence windows across
/// files), so a later span on an earlier path serves from
/// cache with no fresh subprocess. Proven by removing the
/// mirror: cached reads still succeed, byte-identically —
/// the follow-up ranges were never read before the break,
/// so no lines-cache entry can serve them.
#[tokio::test]
async fn blob_cache_retains_interleaved_paths() {
    let root = tempdir("tools-blob-interleave");
    let (tools, mirror, _runner, _base, _head) = setup_tools_full(&root).await;
    let (first, total) = tools.read_lines("bulk.txt", 1, 2).await.expect("bulk head");
    assert_eq!(first.join("\n"), "bulkline 1\nbulkline 2");
    assert_eq!(total, 101);
    tools
        .read_lines("many-lines.txt", 1, 2)
        .await
        .expect("many head");

    std::fs::remove_dir_all(&mirror.path).expect("break mirror");

    let (slice, total) = tools
        .read_lines("bulk.txt", 60, 61)
        .await
        .expect("bulk blob retained across interleave");
    assert_eq!(slice.join("\n"), "bulkline 60\nbulkline 61");
    assert_eq!(total, 101);
    let (slice, total) = tools
        .read_lines("many-lines.txt", 60, 61)
        .await
        .expect("many blob retained");
    assert_eq!(slice.join("\n"), "cad57-many-0060\ncad57-many-0061");
    assert_eq!(total, 2000);
}

/// `read_file` and `read_lines` share the blob cache —
/// a path fetched by one tool serves the other with no fresh
/// subprocess (same pinned bytes either way).
#[tokio::test]
async fn blob_cache_shared_between_read_file_and_read_lines() {
    let root = tempdir("tools-blob-cross-method");
    let (tools, mirror, _runner, _base, _head) = setup_tools_full(&root).await;
    let shown = tools.read_file("src/main.rs").await.expect("read_file");
    assert!(
        shown.text.contains("println!(\"world\")"),
        "text: {}",
        shown.text
    );

    std::fs::remove_dir_all(&mirror.path).expect("break mirror");

    let (slice, total) = tools
        .read_lines("src/main.rs", 2, 2)
        .await
        .expect("blob shared from read_file fetch");
    assert_eq!(slice.join("\n"), "    println!(\"world\");");
    assert_eq!(total, 3);
}

/// Cache retention never bypasses validation or the
/// secret deny — both reject before any cache leg, even
/// with the mirror gone and blobs retained.
#[tokio::test]
async fn blob_cache_never_bypasses_deny_or_validation() {
    let root = tempdir("tools-blob-deny-first");
    let (tools, mirror, _runner, _base, _head) = setup_tools_full(&root).await;
    tools
        .read_lines("bulk.txt", 1, 1)
        .await
        .expect("prime cache");
    std::fs::remove_dir_all(&mirror.path).expect("break mirror");

    let denied = tools
        .read_lines(".env", 1, 1)
        .await
        .expect_err("secret denied before cache");
    assert!(
        matches!(denied, ReadLinesError::InvalidPath),
        "direct-secret leg: {denied:?}"
    );
    let invalid = tools
        .read_lines("bulk.txt", 0, 1)
        .await
        .expect_err("range validated before cache");
    assert!(
        matches!(invalid, ReadLinesError::InvalidRange),
        "range leg: {invalid:?}"
    );
}

/// Security B2: a file renamed FROM a secret path is denied by
/// every content tool, not only `file_diff` — its bytes are
/// secret bytes under a clean name.
#[tokio::test]
async fn renamed_from_secret_is_denied_by_all_content_tools() {
    let root = tempdir("tools-renamed-secret");
    let work = root.join("work");
    std::fs::create_dir_all(work.join("src")).expect("mkdir src");
    run_command(
        Command::new("git")
            .current_dir(&work)
            .args(["init", "-q", "-b", "main"]),
    );
    let env_body: String = (0..20)
        .map(|i| format!("KEY_{i}=canaryvalue{i:02}\n"))
        .collect();
    std::fs::write(work.join(".env"), &env_body).expect("write env");
    std::fs::write(work.join("src/main.rs"), "fn main() {}\n").expect("write main");
    let base = commit_all(&work, "base");
    run_command(
        Command::new("git")
            .current_dir(&work)
            .args(["mv", ".env", "visible.txt"]),
    );
    let mut tweaked = env_body.clone();
    tweaked.push_str("EXTRA=canaryvalue99\n");
    std::fs::write(work.join("visible.txt"), &tweaked).expect("tweak renamed");
    let head = commit_all(&work, "head");

    let remote = root.join("remote.git");
    run_command(Command::new("git").args([
        "clone",
        "--bare",
        "-q",
        &work.to_string_lossy(),
        &remote.to_string_lossy(),
    ]));
    let remote_url = format!("file://{}", remote.display());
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
    .expect("ensure mirror");
    mirror.fetch_sha(&runner, &head).await.expect("fetch head");
    let tools = RepoTools::new(mirror, runner, &base, &head)
        .await
        .expect("repo tools (deny-set construction must succeed here)");

    let err = tools
        .read_file("visible.txt")
        .await
        .expect_err("renamed-from-secret read_file must deny");
    assert!(err.to_string().contains("renamed from a secret"), "{err}");
    let renamed_err = tools
        .read_lines("visible.txt", 1, 1)
        .await
        .expect_err("renamed-from-secret read_lines must deny");
    assert!(
        matches!(renamed_err, ReadLinesError::SecretDenied),
        "renamed-secret leg classified SecretDenied: {renamed_err:?}"
    );
    assert_eq!(
        renamed_err.span_read_failure(),
        SpanReadFailure::SecretDenied,
        "closed capture tag for the renamed-secret leg"
    );
    assert!(tools.file_diff("visible.txt").await.is_err());

    let hits = tools.search("canaryvalue").await.expect("search runs");
    assert!(
        !hits.text.contains("visible.txt"),
        "search must not surface the renamed secret: {}",
        hits.text
    );
    assert!(
        !hits.text.contains("canaryvalue99"),
        "renamed bytes must not leak via search: {}",
        hits.text
    );

    let listing = tools.list_files(None).expect("list runs");
    assert!(
        !listing.text.contains("visible.txt"),
        "renamed secret must not be listed: {}",
        listing.text
    );
}

#[tokio::test]
async fn file_diff_withholds_deleted_content_and_redacts_credentials() {
    // File_diff served the full removal
    // diff for deleted files (every removed line, credentials
    // included) even though prep strips deletions entirely.
    // Deleted paths now serve a withheld stub, and served diff
    // text is credential-redacted.
    let root = tempdir("tools-deleted-diff");
    let work = root.join("work");
    std::fs::create_dir_all(work.join("src")).expect("mkdir src");
    run_command(
        Command::new("git")
            .current_dir(&work)
            .args(["init", "-q", "-b", "main"]),
    );
    std::fs::write(work.join("src/main.rs"), "fn main() {}\n").expect("write main");
    std::fs::write(
        work.join("src/gone.rs"),
        "const OLD_KEY: &str = \"AKIAIOSFODNN7EXAMPLE\";\nfn gone() {}\n",
    )
    .expect("write gone");
    std::fs::write(work.join("src/leak.rs"), "fn leak() {}\n").expect("write leak");
    let base = commit_all(&work, "base");

    std::fs::remove_file(work.join("src/gone.rs")).expect("delete gone");
    std::fs::write(
        work.join("src/leak.rs"),
        "fn leak() {}\nconst K: &str = \"AKIAIOSFODNN7EXAMPLE\";\n",
    )
    .expect("rewrite leak");
    let head = commit_all(&work, "head");

    let remote = root.join("remote.git");
    run_command(Command::new("git").args([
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
    let tools = RepoTools::new(mirror, runner, &base, &head)
        .await
        .expect("repo tools");

    let deleted = tools
        .file_diff("src/gone.rs")
        .await
        .expect("deleted diff stub");
    assert!(
        deleted.withheld,
        "deleted path serves a withheld stub: {}",
        deleted.text
    );
    assert!(
        deleted.text.contains("content withheld"),
        "deleted path serves stub: {}",
        deleted.text
    );
    assert!(
        !deleted.text.contains("AKIAIOSFODNN7EXAMPLE") && !deleted.text.contains("fn gone"),
        "removed content must not egress: {}",
        deleted.text
    );

    let leak = tools.file_diff("src/leak.rs").await.expect("leak diff");
    assert!(
        !leak.text.contains("AKIAIOSFODNN7EXAMPLE"),
        "credential shape redacted in served diff: {}",
        leak.text
    );
    assert!(
        leak.text.contains("fn leak"),
        "diff body otherwise intact: {}",
        leak.text
    );
}

/// C5 argv-audit pin: model-supplied paths with a
/// leading-dash component are refused at the RepoTools gate
/// (`path_rejection_reason`) before any git argv is built, so
/// option injection through a path argument cannot occur.
#[tokio::test]
async fn dash_leading_paths_are_rejected() {
    let root = tempdir("tools-dash-path");
    let (tools, _base, _head) = setup_tools(&root).await;
    assert!(tools.read_file("-rf").await.is_err());
    assert!(tools.read_file("-").await.is_err());
    assert!(tools.read_file("src/-main.rs").await.is_err());
}

/// Memoisation pin: repeated reads over the pinned mirror
/// serve byte-identical results (the memo changes no served
/// byte — it only skips the git subprocess).
#[tokio::test]
async fn repeated_reads_serve_byte_identical_results() {
    let root = tempdir("tools-memo");
    let (tools, _base, _head) = setup_tools(&root).await;

    let first = tools.read_file("src/main.rs").await.expect("read 1");
    let second = tools.read_file("src/main.rs").await.expect("read 2");
    assert_eq!(first, second);

    let first = tools.list_files(None).expect("list 1");
    let second = tools.list_files(None).expect("list 2");
    assert_eq!(first, second);
    let first = tools.list_files(Some("src")).expect("list src 1");
    let second = tools.list_files(Some("src/")).expect("list src 2");
    assert_eq!(
        first, second,
        "slash-normalised prefixes share the memo entry"
    );

    let first = tools.search("world").await.expect("search 1");
    let second = tools.search("world").await.expect("search 2");
    assert_eq!(first, second);

    let first = tools.file_diff("src/main.rs").await.expect("diff 1");
    let second = tools.file_diff("src/main.rs").await.expect("diff 2");
    assert_eq!(first, second);

    let first = tools
        .read_lines("src/main.rs", 1, 2)
        .await
        .expect("lines 1");
    let second = tools
        .read_lines("src/main.rs", 1, 2)
        .await
        .expect("lines 2");
    assert_eq!(first, second);
}

/// Waste-ledger byte pin (token-cost synthesis lever 6):
/// serialized tool schemas are byte-stable; a deliberate slimming
/// updates these constants in the same commit and records the
/// byte diff in the PR body.
const TOOL_DEFS_GOLDEN_SHA256: &str =
    "c3dc72d4818373d7a335549dd14d7f9f9202d904b6b02bb9f538fd3215dbd51f";
const TOOL_DEFS_GOLDEN_BYTES: usize = 1786;

#[test]
fn tool_defs_serialized_bytes_are_stable() {
    let bytes = serde_json::to_vec(&RepoTools::tool_defs()).expect("serialize tool defs");
    assert_eq!(fixtures::sha256_hex(&bytes), TOOL_DEFS_GOLDEN_SHA256);
    assert_eq!(bytes.len(), TOOL_DEFS_GOLDEN_BYTES);
}

fn assert_no_numeric_bounds(value: &serde_json::Value) {
    match value {
        serde_json::Value::Object(map) => {
            for (key, child) in map {
                assert!(
                    key != "minimum" && key != "maximum",
                    "tool schema must not carry numeric bound {key:?}"
                );
                assert_no_numeric_bounds(child);
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                assert_no_numeric_bounds(item);
            }
        }
        _ => {}
    }
}

#[test]
fn tool_defs_have_no_numeric_bounds() {
    for def in RepoTools::tool_defs() {
        assert_no_numeric_bounds(&def.parameters);
    }
}

#[tokio::test]
async fn read_file_range_windows_past_line_400() {
    let root = tempdir("tools-read-range");
    let (tools, _base, _head) = setup_tools(&root).await;

    let page = tools
        .read_file_range("many-lines.txt", Some(401), Some(800))
        .await
        .expect("window 401-800");
    assert!(!page.truncated, "requested 400-line window is complete");
    assert!(
        page.text.contains("   401| cad57-many-0401"),
        "window starts at requested line: {}",
        page.text
    );
    assert!(
        page.text.contains("   800| cad57-many-0800"),
        "window includes end line: {}",
        page.text
    );
    assert!(
        !page.text.contains("   400|"),
        "previous page must not leak into this window"
    );
    assert!(
        !page.text.contains("   801|"),
        "next page must not leak into this window"
    );
    assert!(
        page.text
            .contains("[showing lines 401-800 of 2000; next start_line: 801]"),
        "pagination footer names bounds: {}",
        page.text
    );
    assert_eq!(page.served_span, Some((401, 800)));

    let first = tools
        .read_file_range("many-lines.txt", Some(1), Some(400))
        .await
        .expect("window 1-400");
    assert!(
        first
            .text
            .contains("[showing lines 1-400 of 2000; next start_line: 401]"),
        "first page footer: {}",
        first.text
    );
    // 1..=400 is the requested window; no leftover in-range lines, so
    // the per-call line cap does not flag truncation.
    assert!(
        !first.truncated,
        "serving the exact requested 400-line window is complete"
    );

    let defaulted = tools.read_file("many-lines.txt").await.expect("default");
    assert!(defaulted.truncated);
    assert!(
        defaulted.text.contains(
            "[showing lines 1-400 of 2000; next start_line: 401]\n[truncated at 400 lines]\n"
        ),
        "footer precedes the cap marker: {}",
        defaulted.text
    );
    assert_eq!(defaulted.served_span, Some((1, 400)));

    let last = tools
        .read_file_range("many-lines.txt", Some(1601), Some(2000))
        .await
        .expect("last page");
    assert!(
        last.text.contains("[showing lines 1601-2000 of 2000]"),
        "last page footer names bounds: {}",
        last.text
    );
    assert!(
        !last.text.contains("next start_line"),
        "EOF window must omit next start_line: {}",
        last.text
    );
}

#[tokio::test]
async fn read_file_range_rejects_zero_and_inverted_bounds() {
    let root = tempdir("tools-read-range-bad");
    let (tools, _base, _head) = setup_tools(&root).await;

    let zero = tools
        .read_file_range("src/main.rs", Some(0), None)
        .await
        .expect_err("start_line 0");
    assert!(zero.to_string().contains("1-based"), "zero start: {zero}");

    let inverted = tools
        .read_file_range("src/main.rs", Some(5), Some(2))
        .await
        .expect_err("end < start");
    assert!(
        inverted.to_string().contains("end_line"),
        "inverted: {inverted}"
    );
}

#[tokio::test]
async fn read_file_range_past_eof_is_a_notice_not_content() {
    let root = tempdir("tools-read-range-eof");
    let (tools, _base, _head) = setup_tools(&root).await;

    let past = tools
        .read_file_range("src/main.rs", Some(99), None)
        .await
        .expect("past eof");
    assert!(
        past.text.contains("requested start_line 99 is past EOF"),
        "notice: {}",
        past.text
    );
    assert!(!past.truncated);
    assert!(!past.withheld);
    assert_eq!(past.served_span, None);
    assert!(past.past_eof, "typed past-EOF flag must be set");
    assert!(
        !past.text.contains('|'),
        "past-EOF must not number phantom lines: {}",
        past.text
    );
}

#[tokio::test]
async fn read_file_range_redacts_multiline_credentials() {
    let root = tempdir("tools-read-range-redact");
    let (tools, _base, _head) = setup_tools(&root).await;

    let split = tools
        .read_file_range("split-credential.txt", Some(1), Some(3))
        .await
        .expect("ranged split");
    assert!(
        !split.text.contains("abcdefgh12345678"),
        "window redaction missed split bearer: {}",
        split.text
    );
    assert!(
        split.text.contains("3| after"),
        "line numbers shifted after multi-line match: {}",
        split.text
    );

    let mid = tools
        .read_file_range("split-credential.txt", Some(2), Some(3))
        .await
        .expect("mid-window split");
    assert!(
        !mid.text.contains("abcdefgh12345678"),
        "sliced window leaked split bearer: {}",
        mid.text
    );
    assert!(
        mid.text.contains("3| after"),
        "mid-window lost following line: {}",
        mid.text
    );

    let pem = tools
        .read_file_range("split-pem.txt", Some(2), Some(2))
        .await
        .expect("mid-body pem");
    assert!(
        !pem.text.contains("MIISECRETBODYLINE"),
        "sliced window leaked PEM body: {}",
        pem.text
    );
    assert!(
        pem.text.contains("«redacted»"),
        "PEM body must be masked: {}",
        pem.text
    );
}

#[tokio::test]
async fn read_file_range_byte_cap_in_window() {
    let root = tempdir("tools-read-range-bytes");
    let (tools, _base, _head) = setup_tools(&root).await;

    let windowed = tools
        .read_file_range("long-lines.txt", Some(10), None)
        .await
        .expect("byte-capped window");
    assert!(windowed.truncated, "64 KiB still binds inside a range");
    assert!(
        windowed.text.contains("[truncated at 64 KiB]\n"),
        "byte-only marker: {}",
        windowed.text
    );
    assert!(
        windowed.text.contains("[showing lines 10-"),
        "footer starts at requested start: {}",
        windowed.text
    );
    assert_eq!(windowed.served_span.map(|(s, _)| s), Some(10));
}

#[tokio::test]
async fn read_file_truncates_single_line_over_byte_cap() {
    let root = tempdir("tools-read-huge-line");
    let mut body = "x".repeat(MAX_READ_FILE_BYTES - 1);
    body.push('é');
    body.push_str("TAILSHOULDNOTAPPEAR\n");
    let (mirror, runner, base, head) = setup_custom_repo(
        &root,
        vec![
            ("huge.txt".to_string(), body.into_bytes()),
            ("src/main.rs".to_string(), b"fn main() {}\n".to_vec()),
        ],
        vec![(
            "src/main.rs".to_string(),
            b"fn main() { println!(\"x\"); }\n".to_vec(),
        )],
        &[],
    )
    .await;
    let tools = RepoTools::new(mirror, runner, &base, &head)
        .await
        .expect("repo tools");

    let served = tools.read_file("huge.txt").await.expect("huge line");
    assert!(served.truncated, "single oversize line must byte-cap");
    assert!(
        served.text.contains("[truncated at 64 KiB]\n"),
        "byte-only marker: {}",
        served.text
    );
    assert!(
        !served.text.contains("TAILSHOULDNOTAPPEAR"),
        "truncated line leaked the tail: {}",
        served.text
    );
    assert!(
        !served.text.contains('é'),
        "cut must land on a UTF-8 boundary, not mid-character: {}",
        served.text
    );
}

#[tokio::test]
async fn search_path_prefix_scopes_hits() {
    let root = tempdir("tools-search-prefix");
    let (tools, _base, _head) = setup_tools(&root).await;

    let scoped = tools
        .search_scoped("world", Some("src/"), DEFAULT_SEARCH_CONTEXT_LINES)
        .await
        .expect("src prefix");
    assert!(
        scoped.text.contains("src/main.rs"),
        "src prefix missed main: {}",
        scoped.text
    );
    assert!(
        !scoped.text.contains("dir with space"),
        "src prefix leaked other dir: {}",
        scoped.text
    );

    let file = tools
        .search_scoped("world", Some("src/main.rs"), 0)
        .await
        .expect("file prefix");
    assert!(file.text.contains("src/main.rs:2:"));
    assert!(!file.text.contains("dir with space"));

    let spaced = tools
        .search_scoped("world again", Some("dir with space"), 0)
        .await
        .expect("literal spaced prefix");
    assert!(
        spaced.text.contains("dir with space/a file.txt"),
        "literal pathspec missed spaced dir: {}",
        spaced.text
    );

    tools
        .search_scoped("world", Some("../etc"), 0)
        .await
        .expect_err("traversal prefix");
    tools
        .search_scoped("world", Some(".ssh"), 0)
        .await
        .expect_err("secret dir prefix");
    tools
        .search_scoped("world", Some(".gnupg"), 0)
        .await
        .expect_err("gnupg prefix");
    tools
        .search_scoped("world", Some(".aws"), 0)
        .await
        .expect_err("aws prefix");
    tools
        .search_scoped("world", Some("/"), 0)
        .await
        .expect_err("root slash prefix");
    tools
        .search_scoped("world", Some("///"), 0)
        .await
        .expect_err("triple-slash prefix");
}

#[tokio::test]
async fn search_context_lines_default_and_bounds() {
    let root = tempdir("tools-search-context");
    let (tools, _base, _head) = setup_tools(&root).await;

    let defaulted = tools.search("world").await.expect("default context");
    assert!(
        defaulted.text.contains("src/main.rs:1-") || defaulted.text.contains("src/main.rs:1:"),
        "default context includes neighbours: {}",
        defaulted.text
    );
    assert!(defaulted.text.contains("src/main.rs:2:"));

    let none = tools
        .search_scoped("world", Some("src/main.rs"), 0)
        .await
        .expect("zero context");
    assert!(none.text.contains("src/main.rs:2:"));
    assert!(
        !none.text.contains("src/main.rs:1-"),
        "zero context must not emit neighbour rows: {}",
        none.text
    );

    let wide = tools
        .search_scoped("world", Some("src/main.rs"), MAX_SEARCH_CONTEXT_LINES)
        .await
        .expect("max context");
    assert!(wide.text.contains("src/main.rs:2:"));

    tools
        .search_scoped("world", None, MAX_SEARCH_CONTEXT_LINES + 1)
        .await
        .expect_err("context > 5");
}

#[tokio::test]
async fn search_context_lines_redact_neighbours() {
    let root = tempdir("tools-search-context-redact");
    let (tools, _base, _head) = setup_tools(&root).await;

    // Line above the canary in notes.txt is ordinary prose; searching
    // that prose with context 1 must still mask the token on the
    // neighbour line.
    let hits = tools
        .search_scoped("example config notes", Some("notes.txt"), 1)
        .await
        .expect("context redaction");
    assert!(
        !hits.text.contains("sk-1234567890abcdef"),
        "credential leaked via search context: {}",
        hits.text
    );
    assert!(hits.text.contains("«redacted»") && hits.text.contains("example config notes"));

    let split_hits = tools
        .search_scoped("after", Some("split-credential.txt"), 1)
        .await
        .expect("split-credential search");
    assert!(
        !split_hits.text.contains("abcdefgh12345678"),
        "search context leaked split bearer: {}",
        split_hits.text
    );
    assert!(
        split_hits.text.contains("after"),
        "search missed following line: {}",
        split_hits.text
    );

    let pem_hits = tools
        .search_scoped("after-pem", Some("split-pem.txt"), 2)
        .await
        .expect("split-pem search");
    assert!(
        !pem_hits.text.contains("MIISECRETBODYLINE"),
        "search context leaked PEM body: {}",
        pem_hits.text
    );
    assert!(
        pem_hits.text.contains("after-pem"),
        "search missed after-pem: {}",
        pem_hits.text
    );
}

#[tokio::test]
async fn search_rendered_output_caps_at_32kib() {
    let root = tempdir("tools-search-32k");
    let (tools, _base, _head) = setup_tools(&root).await;

    let hits = tools
        .search_scoped("cad57-century-", None, MAX_SEARCH_CONTEXT_LINES)
        .await
        .expect("wide context century");
    assert!(
        hits.truncated,
        "100 hits × 5 context lines must hit the render cap"
    );
    assert!(
        hits.text.contains("[truncated at 32 KiB]"),
        "render-cap footer missing: {}",
        hits.text
    );
    assert!(
        hits.text.len() <= MAX_SEARCH_OUTPUT_BYTES + 64,
        "served search output {} exceeded slack around the 32 KiB cap",
        hits.text.len()
    );
}

/// Custom-repo setup over a real bare mirror: base files, head
/// rewrites, and paths deleted at head. Returns the
/// construction pieces so each pin builds `RepoTools` itself
/// (default or capped seam).
async fn setup_custom_repo(
    root: &Path,
    base_files: Vec<(String, Vec<u8>)>,
    head_files: Vec<(String, Vec<u8>)>,
    deleted_at_head: &[&str],
) -> (BareMirror, GitRunner, String, String) {
    let work = root.join("work");
    std::fs::create_dir_all(&work).expect("mkdir work");
    run_command(
        Command::new("git")
            .current_dir(&work)
            .args(["init", "-q", "-b", "main"]),
    );
    let write_files = |files: &[(String, Vec<u8>)]| {
        for (path, bytes) in files {
            let full = work.join(path);
            if let Some(parent) = full.parent() {
                std::fs::create_dir_all(parent).expect("mkdir parent");
            }
            std::fs::write(&full, bytes).expect("write file");
        }
    };
    write_files(&base_files);
    let base = commit_all(&work, "base");
    write_files(&head_files);
    for path in deleted_at_head {
        std::fs::remove_file(work.join(path)).expect("delete file");
    }
    let head = commit_all(&work, "head");
    let remote = root.join("remote.git");
    run_command(Command::new("git").args([
        "clone",
        "--bare",
        "-q",
        &work.to_string_lossy(),
        &remote.to_string_lossy(),
    ]));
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
    (mirror, runner, base, head)
}

#[tokio::test]
async fn read_file_omits_binary_blob_and_mixed_content() {
    // NUL-bearing blobs are omitted whole — never lossy-served,
    // never partially served (mixed text/binary).
    let root = tempdir("tools-binary-omit");
    let binary: Vec<u8> = vec![0x50, 0x4B, 0x00, 0xFF, 0x10, 0x00, 0x42];
    let mut mixed: Vec<u8> = b"visible text line\n".to_vec();
    mixed.extend_from_slice(&[0x00, 0xFF, 0xFE]);
    mixed.extend_from_slice(b"trailing\n");
    let (mirror, runner, base, head) = setup_custom_repo(
        &root,
        vec![
            ("blob.bin".to_string(), binary.clone()),
            ("mixed.txt".to_string(), mixed.clone()),
            ("src/main.rs".to_string(), b"fn main() {}\n".to_vec()),
        ],
        vec![(
            "src/main.rs".to_string(),
            b"fn main() { println!(\"x\"); }\n".to_vec(),
        )],
        &[],
    )
    .await;
    let tools = RepoTools::new(mirror, runner, &base, &head)
        .await
        .expect("repo tools");

    let blob = tools.read_file("blob.bin").await.expect("read binary");
    assert_eq!(
        blob.text,
        format!("[binary file: {} bytes, content omitted]", binary.len())
    );
    assert!(!blob.truncated);

    let mixed_result = tools.read_file("mixed.txt").await.expect("read mixed");
    assert_eq!(
        mixed_result.text,
        format!("[binary file: {} bytes, content omitted]", mixed.len()),
        "mixed text/binary blobs omit whole, never partially serve"
    );
    assert!(!mixed_result.text.contains("visible text"));
}

#[tokio::test]
async fn list_files_cap_exactly_500_untruncated_501_flagged() {
    // Exactly the entry cap serves untruncated; one past flags
    // truncation and serves exactly the cap.
    let generated = |count: usize| -> Vec<(String, Vec<u8>)> {
        (0..count)
            .map(|i| (format!("src/f{i:03}.txt"), b"x\n".to_vec()))
            .collect()
    };
    let main_v1 = ("src/main.rs".to_string(), b"fn main() {}\n".to_vec());
    let main_v2 = (
        "src/main.rs".to_string(),
        b"fn main() { println!(\"x\"); }\n".to_vec(),
    );

    let root_exact = tempdir("tools-list-500");
    let mut exact_files = generated(499);
    exact_files.push(main_v1.clone());
    let (mirror, runner, base, head) =
        setup_custom_repo(&root_exact, exact_files, vec![main_v2.clone()], &[]).await;
    let tools = RepoTools::new(mirror, runner, &base, &head)
        .await
        .expect("repo tools");
    let exact = tools.list_files(None).expect("list exact");
    assert!(!exact.truncated, "exactly 500 entries serve untruncated");
    assert_eq!(exact.text.lines().count(), 500);

    let root_over = tempdir("tools-list-501");
    let mut over_files = generated(500);
    over_files.push(main_v1);
    let (mirror, runner, base, head) =
        setup_custom_repo(&root_over, over_files, vec![main_v2], &[]).await;
    let tools = RepoTools::new(mirror, runner, &base, &head)
        .await
        .expect("repo tools");
    let over = tools.list_files(None).expect("list over");
    assert!(over.truncated, "501 entries flag truncation");
    assert_eq!(over.text.lines().count(), 500, "serves exactly the cap");
    assert!(over.text.contains("src/f499.txt"), "500th entry served");
    assert!(!over.text.contains("src/main.rs"), "sorted tail held back");
}

#[tokio::test]
async fn tools_cannot_read_foreign_revision_blobs() {
    // Tools resolve against the head tree snapshot only: head
    // content serves; base-only paths are invisible.
    let root = tempdir("tools-foreign-sha");
    let (mirror, runner, base, head) = setup_custom_repo(
        &root,
        vec![
            ("src/main.rs".to_string(), b"base version\n".to_vec()),
            ("src/gone.rs".to_string(), b"only at base\n".to_vec()),
        ],
        vec![
            ("src/main.rs".to_string(), b"head version\n".to_vec()),
            ("src/new.rs".to_string(), b"only at head\n".to_vec()),
        ],
        &["src/gone.rs"],
    )
    .await;
    let tools = RepoTools::new(mirror, runner, &base, &head)
        .await
        .expect("repo tools");

    let main = tools
        .read_file("src/main.rs")
        .await
        .expect("read head main");
    assert!(main.text.contains("head version"), "text: {}", main.text);
    assert!(!main.text.contains("base version"), "text: {}", main.text);
    let gone = tools.read_file("src/gone.rs").await;
    assert!(gone.is_err(), "base-only path must be invisible at head");
}

#[tokio::test]
async fn repo_tools_construction_fails_closed_on_truncated_diff_names() {
    // A diff-names listing truncated at the byte cap fails
    // construction closed under its distinct operation tag;
    // driven through the injectable cap seam at 8 bytes
    // instead of a generated listing past the production cap.
    let root = tempdir("tools-diff-names-cap");
    let (mirror, runner, base, head) = setup_custom_repo(
        &root,
        vec![
            ("src/a.rs".to_string(), b"a\n".to_vec()),
            ("src/b.rs".to_string(), b"b\n".to_vec()),
            ("src/c.rs".to_string(), b"c\n".to_vec()),
        ],
        vec![
            ("src/a.rs".to_string(), b"a2\n".to_vec()),
            ("src/b.rs".to_string(), b"b2\n".to_vec()),
            ("src/c.rs".to_string(), b"c2\n".to_vec()),
        ],
        &[],
    )
    .await;
    let tools = RepoTools::new(mirror.clone(), runner.clone(), &base, &head)
        .await
        .expect("default cap constructs");
    drop(tools);

    let err = RepoTools::new_with_diff_names_cap(mirror, runner, &base, &head, 8)
        .await
        .expect_err("8-byte cap must fail closed");
    assert!(
        matches!(
            err,
            caduceus::infra::error::CaduceusError::Git {
                operation: "mirror-diff-names-truncated",
                ..
            }
        ),
        "truncated listing keeps its distinct operation tag: {err:?}"
    );
}
