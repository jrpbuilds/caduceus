//! Two-tier coverage: turn-1 visibility, deleted/rename
//! accounting, and genuine Partial scope.

use caduceus::infra::config::Config;
use caduceus::llm::types::{ChatResponse, ToolCall};
use caduceus::repo::mirror::BareMirror;
use caduceus::review::engine::finder::build_messages;
use caduceus::review::engine::lanes::CORRECTNESS_LANE;
use caduceus::review::engine::prep::{build_prep, AddedLine, ChangedFile, PrepBundle, PrepInputs};
use caduceus::review::engine::r#loop::LoopBudgets;
use caduceus::review::engine::synth::CoverageReport;
use caduceus::review::engine::tools::RepoTools;
use caduceus::review::engine::{run_engine, EngineInputs};
use caduceus::review::{validate_review_result, RepositoryId, ReviewTarget, RunMeta};
use caduceus::worktree::GitRunner;
#[path = "../fixtures/mod.rs"]
mod fixtures;
#[path = "../fixtures/git_commit.rs"]
pub mod git_commit;

use fixtures::tempdir;
use fixtures::FakeClient;
use git_commit::{commit_all, run_command};
use std::collections::HashSet;
use std::path::Path;
use std::process::Command;

fn bundle(files: Vec<ChangedFile>) -> PrepBundle {
    PrepBundle {
        schema_version: 1,
        target: ReviewTarget {
            repository: RepositoryId {
                owner: "o".to_string(),
                repo: "r".to_string(),
            },
            pull_request: 1,
            head_sha: "h".to_string(),
            base_sha: "b".to_string(),
            base_ref: "main".to_string(),
            merge_base: "b".to_string(),
        },
        pr_title: "t".to_string(),
        pr_body: String::new(),
        discussion: String::new(),
        changed_files: files,
        skipped_files: Vec::new(),
        prior_findings: Vec::new(),
    }
}

fn changed(path: &str, status: char, diff: String) -> ChangedFile {
    ChangedFile {
        path: path.to_string(),
        orig_path: None,
        status,
        diff,
        added_lines: Vec::new(),
    }
}

fn visible_set(prep: &PrepBundle) -> HashSet<String> {
    build_messages(prep, None, None, &CORRECTNESS_LANE)
        .visibility
        .verbatim_paths
        .into_iter()
        .collect()
}

fn user_of(prep: &PrepBundle) -> String {
    build_messages(prep, None, None, &CORRECTNESS_LANE).messages[1]
        .content
        .clone()
        .expect("user")
}

#[test]
fn surviving_deleted_block_is_verbatim() {
    let prep = bundle(vec![
        changed("src/main.rs", 'M', "@@ -1 +1 @@\n-a\n+b\n".to_string()),
        changed("src/gone.rs", 'D', String::new()),
    ]);
    let visible = visible_set(&prep);
    assert!(visible.contains("src/main.rs"));
    assert!(
        visible.contains("src/gone.rs"),
        "deleted heading/section that survived intact is verbatim"
    );
    let report = CoverageReport::new(
        &prep,
        &visible,
        &HashSet::new(),
        &[("core/correctness".to_string(), "clean")],
        false,
        3,
        false,
        prep.changed_files.len(),
    );
    assert_eq!(report.diffs_seen, 2);
    assert_eq!(report.unseen, 0);
    assert_eq!(report.deep_read_reviewable, 0);
    assert_eq!(report.partial_reason, None);
}

#[test]
fn omitted_or_sliced_deleted_file_stays_unseen() {
    // Deletions sort last; prime trim stubs the tail, so the
    // deletion block does not survive intact.
    let mut files: Vec<ChangedFile> = (0..20)
        .map(|i| {
            changed(
                &format!("src/f{i}.rs"),
                'M',
                format!("@@ -1 +1 @@ MARKER{i}\n+{}", "x".repeat(20 * 1024)),
            )
        })
        .collect();
    files.push(changed("src/gone.rs", 'D', String::new()));
    let prep = bundle(files);
    let visible = visible_set(&prep);
    assert!(
        !visible.contains("src/gone.rs"),
        "deleted section cut or omitted from turn 1 is unseen"
    );
    let report = CoverageReport::new(
        &prep,
        &visible,
        &HashSet::new(),
        &[("core/correctness".to_string(), "clean")],
        false,
        3,
        false,
        prep.changed_files.len(),
    );
    assert!(report.unseen_paths.iter().any(|p| p == "src/gone.rs"));
    assert_eq!(report.partial_reason, Some("unexamined files remain"));
}

#[test]
fn prime_trim_stubs_stay_unseen() {
    let files: Vec<ChangedFile> = (0..20)
        .map(|i| {
            let mut file = changed(
                &format!("src/f{i}.rs"),
                'M',
                format!("@@ -1 +1 @@ MARKER{i}\n+{}", "x".repeat(32 * 1024)),
            );
            file.added_lines = vec![AddedLine {
                line: 1,
                text: String::new(),
            }];
            file
        })
        .collect();
    let prep = bundle(files);
    let user = user_of(&prep);
    let visible = visible_set(&prep);
    assert!(visible.contains("src/f0.rs"), "first file stays verbatim");
    assert!(
        !visible.contains("src/f19.rs"),
        "stubbed tail file is unseen, not verbatim"
    );
    assert!(user.contains("diff for src/f19.rs"), "stub heading remains");
    assert!(!user.contains("MARKER19"), "stub omits the full diff");
    let report = CoverageReport::new(
        &prep,
        &visible,
        &HashSet::new(),
        &[("core/correctness".to_string(), "clean")],
        false,
        3,
        false,
        prep.changed_files.len(),
    );
    assert!(report.unseen > 0);
    assert_eq!(report.partial_reason, Some("unexamined files remain"));
}

#[test]
fn ceiling_slice_or_budget_drop_keeps_cut_file_unseen() {
    let prep = bundle(
        (0..8)
            .map(|i| {
                changed(
                    &format!("src/f{i}.rs"),
                    'A',
                    format!("@@ -1 +1 @@ MARKER{i}\n+{}", "x".repeat(300 * 1024)),
                )
            })
            .collect(),
    );
    let user = user_of(&prep);
    let visible = visible_set(&prep);
    let missing: Vec<&str> = prep
        .changed_files
        .iter()
        .filter(|file| {
            !user.contains(&format!(
                "MARKER{}",
                file.path
                    .trim_start_matches("src/f")
                    .trim_end_matches(".rs")
            ))
        })
        .map(|file| file.path.as_str())
        .collect();
    assert!(
        !missing.is_empty(),
        "prompt budget must drop or slice at least one full diff"
    );
    for path in missing {
        assert!(
            !visible.contains(path),
            "{path} lost its full diff block and must be unseen"
        );
    }
    let report = CoverageReport::new(
        &prep,
        &visible,
        &HashSet::new(),
        &[("core/correctness".to_string(), "clean")],
        false,
        3,
        false,
        prep.changed_files.len(),
    );
    assert!(report.unseen > 0);
    assert_eq!(report.partial_reason, Some("unexamined files remain"));
}

#[test]
fn verbatim_diffs_without_tool_reads_are_clean_scope() {
    let prep = bundle(vec![changed(
        "src/main.rs",
        'M',
        "@@ -1 +1 @@\n-a\n+b\n".to_string(),
    )]);
    let visible = visible_set(&prep);
    let report = CoverageReport::new(
        &prep,
        &visible,
        &HashSet::new(),
        &[("core/correctness".to_string(), "clean")],
        false,
        3,
        false,
        1,
    );
    assert_eq!(report.diffs_seen, 1);
    assert_eq!(report.deep_read_reviewable, 0);
    assert_eq!(report.examined_paths, 0);
    assert_eq!(report.partial_reason, None);
}

#[test]
fn orig_path_lookup_credits_canonical_changed_path() {
    let mut file = changed("src/new.rs", 'R', "@@ -1 +1 @@\n-a\n+b\n".to_string());
    file.orig_path = Some("src/old.rs".to_string());
    let prep = bundle(vec![file]);
    let deep: HashSet<String> = ["src/old.rs".to_string()].into_iter().collect();
    let report = CoverageReport::new(
        &prep,
        &HashSet::new(),
        &deep,
        &[("core/correctness".to_string(), "clean")],
        false,
        3,
        false,
        1,
    );
    assert_eq!(report.diffs_seen, 1);
    assert_eq!(report.deep_read_reviewable, 1);
    assert_eq!(report.unseen, 0);
}

fn renamed(path: &str, orig: &str) -> ChangedFile {
    let mut file = changed(path, 'R', "@@ -1 +1 @@\n-a\n+b\n".to_string());
    file.orig_path = Some(orig.to_string());
    file
}

fn copied(path: &str, orig: &str) -> ChangedFile {
    let mut file = changed(path, 'C', "@@ -1 +1 @@\n-a\n+b\n".to_string());
    file.orig_path = Some(orig.to_string());
    file
}

fn report_for(prep: &PrepBundle, deep: HashSet<String>) -> CoverageReport {
    CoverageReport::new(
        prep,
        &HashSet::new(),
        &deep,
        &[("core/correctness".to_string(), "clean")],
        false,
        3,
        false,
        1,
    )
}

#[test]
fn file_swap_exact_path_beats_rename_orig() {
    // a.rs <-> b.rs: reading a.rs must credit a.rs, not the
    // rename whose orig_path is a.rs.
    let prep = bundle(vec![
        renamed("src/b.rs", "src/a.rs"),
        renamed("src/a.rs", "src/b.rs"),
    ]);
    assert_eq!(prep.canonical_changed_path("src/a.rs"), Some("src/a.rs"));
    let deep: HashSet<String> = ["src/a.rs".to_string()].into_iter().collect();
    let report = report_for(&prep, deep);
    assert_eq!(report.deep_read_reviewable, 1);
    assert!(
        report.unseen_paths.iter().any(|p| p == "src/b.rs"),
        "unread swap partner stays unseen: {:?}",
        report.unseen_paths
    );
    assert!(
        !report.unseen_paths.iter().any(|p| p == "src/a.rs"),
        "exact-path read credits a.rs: {:?}",
        report.unseen_paths
    );
}

#[test]
fn rename_recreate_exact_path_beats_orig() {
    // old.rs -> new.rs, then A old.rs: reading old.rs credits
    // the recreated file, not the rename target.
    let prep = bundle(vec![
        renamed("src/new.rs", "src/old.rs"),
        changed(
            "src/old.rs",
            'A',
            "@@ -0,0 +1 @@\n+fn old() {}\n".to_string(),
        ),
    ]);
    assert_eq!(
        prep.canonical_changed_path("src/old.rs"),
        Some("src/old.rs")
    );
    let deep: HashSet<String> = ["src/old.rs".to_string()].into_iter().collect();
    let report = report_for(&prep, deep);
    assert_eq!(report.deep_read_reviewable, 1);
    assert!(
        report.unseen_paths.iter().any(|p| p == "src/new.rs"),
        "unread rename target stays unseen: {:?}",
        report.unseen_paths
    );
}

#[test]
fn copy_source_read_does_not_credit_copy() {
    // C old.rs -> new.rs: reading the unchanged source must
    // not credit the copy.
    let prep = bundle(vec![copied("src/new.rs", "src/old.rs")]);
    assert_eq!(prep.canonical_changed_path("src/old.rs"), None);
    assert_eq!(
        prep.canonical_changed_path("src/new.rs"),
        Some("src/new.rs")
    );
    let deep: HashSet<String> = ["src/old.rs".to_string()].into_iter().collect();
    let report = report_for(&prep, deep);
    assert_eq!(
        report.deep_read_reviewable, 0,
        "unchanged copy source is not a reviewable deep-read"
    );
    assert_eq!(report.examined_paths, 1);
    assert!(
        report.unseen_paths.iter().any(|p| p == "src/new.rs"),
        "unread copy stays unseen: {:?}",
        report.unseen_paths
    );
}

struct Harness {
    cfg: Config,
    runner: GitRunner,
    mirror: BareMirror,
    tools: RepoTools,
    target: ReviewTarget,
}

async fn harness_repo(
    root: &Path,
    write_base: impl FnOnce(&Path),
    write_head: impl FnOnce(&Path),
) -> Harness {
    let work = root.join("work");
    std::fs::create_dir_all(work.join("src")).expect("mkdir src");
    run_command(
        Command::new("git")
            .current_dir(&work)
            .args(["init", "-q", "-b", "main"]),
    );
    std::fs::write(work.join("src/main.rs"), "fn main() {}\n").expect("write main");
    write_base(&work);
    let base = commit_all(&work, "base");
    write_head(&work);
    let head = commit_all(&work, "head");
    let remote = root.join("remote.git");
    run_command(Command::new("git").args([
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
    let mirror = BareMirror::ensure(&runner, &cfg, "o", "r", &remote_url, "main")
        .await
        .expect("ensure mirror");
    mirror.fetch_sha(&runner, &head).await.expect("fetch head");
    let tools = RepoTools::new(mirror.clone(), runner.clone(), &base, &head)
        .await
        .expect("tools");
    Harness {
        cfg,
        runner,
        mirror,
        tools,
        target: ReviewTarget {
            repository: RepositoryId {
                owner: "o".to_string(),
                repo: "r".to_string(),
            },
            pull_request: 7,
            head_sha: head,
            base_sha: base.clone(),
            base_ref: "main".to_string(),
            merge_base: base,
        },
    }
}

async fn prep_for(h: &Harness) -> PrepBundle {
    build_prep(
        &h.mirror,
        &h.runner,
        &h.target,
        PrepInputs {
            pr_title: "coverage visibility",
            pr_body: "",
            discussion: "",
            prior_findings: Vec::new(),
            cancel: None,
            max_changed_files: caduceus::review::engine::prep::MAX_CHANGED_FILES,
        },
    )
    .await
    .expect("prep")
}

fn inputs(cfg: &Config) -> EngineInputs<'_> {
    EngineInputs {
        voice_cfg: cfg,
        secret: None,
        instruction: None,
        model: "fake-model".to_string(),
        verifier_model: "fake-verifier".to_string(),
        cancel: None,
        use_tools: true,
        budgets: LoopBudgets::default(),
        coverage_nudge_prototype: false,
        started_at: None,
        finished_at: None,
        prep_timings: None,
    }
}

fn json_response(body: &str) -> ChatResponse {
    ChatResponse {
        content: Some(body.to_string()),
        tool_calls: Vec::new(),
        raw_message: None,
        usage: None,
        model: "fake-model".to_string(),
        finish_reason: Some("stop".to_string()),
        http_attempts: 0,
        retry_sleep_ms: 0,
    }
}

fn tool_response(id: &str, name: &str, arguments: &str) -> ChatResponse {
    ChatResponse {
        content: None,
        raw_message: None,
        tool_calls: vec![ToolCall {
            id: id.to_string(),
            name: name.to_string(),
            arguments: arguments.to_string(),
        }],
        usage: None,
        model: "fake-model".to_string(),
        finish_reason: Some("tool_calls".to_string()),
        http_attempts: 0,
        retry_sleep_ms: 0,
    }
}

const FINDING_JSON: &str = r#"{"findings":[{"severity":"warning","category":"correctness","confidence":80,"title":"loud print","body":"println in library code","path":"src/main.rs","line":2,"line_end":2,"symbol":null,"evidence":[{"path":"src/main.rs","line_start":2,"line_end":2}],"repro":null,"remediation":null}]}"#;

fn verifier_confirmed() -> ChatResponse {
    json_response(
        r#"{"verdict":"confirmed","confidence":95,"rationale":"Confirmed by reread.","category_agrees":true}"#,
    )
}

fn write_main_head(work: &Path) {
    std::fs::write(
        work.join("src/main.rs"),
        "fn main() {\n    println!(\"world\");\n}\n",
    )
    .expect("write main");
}

#[tokio::test]
async fn deleted_file_surviving_turn_one_is_clean_and_withheld_diff_is_not_deep_read() {
    let root = tempdir("coverage-deleted-survives");
    let h = harness_repo(
        &root,
        |work| {
            std::fs::write(work.join("src/gone.rs"), "fn gone() {}\n").expect("write gone");
        },
        |work| {
            std::fs::remove_file(work.join("src/gone.rs")).expect("delete gone");
            write_main_head(work);
        },
    )
    .await;
    let prep = prep_for(&h).await;
    assert!(
        prep.changed_files
            .iter()
            .any(|f| f.path == "src/gone.rs" && f.status == 'D'),
        "deleted file is reviewable"
    );
    let client = FakeClient::laned(
        vec![
            tool_response("c1", "file_diff", r#"{"path":"src/gone.rs"}"#),
            json_response(FINDING_JSON),
        ],
        vec![],
        vec![],
        vec![verifier_confirmed()],
    );
    let (result, capture) = run_engine(&client, &prep, &h.tools, &inputs(&h.cfg))
        .await
        .expect("run publishes");
    let summary = &result.review.as_ref().expect("review").summary;
    assert!(
        summary.contains("**Verdict scope:** clean over the examined set"),
        "surviving deletion block keeps clean scope: {summary}"
    );
    assert!(
        summary.contains("0 changed files read via tools"),
        "withheld deleted file_diff must not credit deep-read: {summary}"
    );
    let coverage = result.meta.coverage.expect("structured coverage");
    assert_eq!(coverage.unseen, 0);
    assert_eq!(coverage.deep_read_reviewable, 0);
    assert_eq!(
        capture.coverage.as_ref().map(|c| c.deep_read_reviewable),
        Some(0)
    );
}

#[tokio::test]
async fn rename_orig_path_file_diff_credits_canonical_path() {
    let root = tempdir("coverage-rename-orig");
    let h = harness_repo(
        &root,
        |work| {
            std::fs::write(work.join("src/old.rs"), "fn old() {}\n").expect("write old");
        },
        |work| {
            run_command(Command::new("git").current_dir(work).args([
                "mv",
                "src/old.rs",
                "src/new.rs",
            ]));
            write_main_head(work);
        },
    )
    .await;
    let prep = prep_for(&h).await;
    let renamed = prep
        .changed_files
        .iter()
        .find(|f| f.path == "src/new.rs")
        .expect("renamed file in prep");
    assert_eq!(renamed.orig_path.as_deref(), Some("src/old.rs"));
    let diff = h
        .tools
        .file_diff("src/old.rs")
        .await
        .expect("orig_path file_diff succeeds");
    assert!(
        !diff.withheld,
        "non-secret rename orig_path is not withheld: {}",
        diff.text
    );
    let client = FakeClient::laned(
        vec![
            tool_response("c1", "file_diff", r#"{"path":"src/old.rs"}"#),
            json_response(FINDING_JSON),
        ],
        vec![],
        vec![],
        vec![verifier_confirmed()],
    );
    let (result, _capture) = run_engine(&client, &prep, &h.tools, &inputs(&h.cfg))
        .await
        .expect("run publishes");
    let coverage = result.meta.coverage.expect("structured coverage");
    assert!(
        coverage.deep_read_reviewable >= 1,
        "orig_path lookup credits the canonical rename path"
    );
}

#[tokio::test]
async fn secret_rename_denial_still_holds() {
    let root = tempdir("coverage-secret-rename");
    let h = harness_repo(
        &root,
        |work| {
            std::fs::write(work.join(".env"), "SECRET=1\n").expect("write env");
        },
        |work| {
            run_command(
                Command::new("git")
                    .current_dir(work)
                    .args(["mv", ".env", "visible.txt"]),
            );
            write_main_head(work);
        },
    )
    .await;
    let err = h
        .tools
        .file_diff("visible.txt")
        .await
        .expect_err("renamed-from-secret file_diff must deny");
    assert!(err.to_string().contains("renamed from a secret"), "{err}");
    let read_err = h
        .tools
        .read_file("visible.txt")
        .await
        .expect_err("renamed-from-secret read_file must deny");
    assert!(
        read_err.to_string().contains("renamed from a secret"),
        "{read_err}"
    );
}

#[tokio::test]
async fn mega_pr_unread_stubs_stay_partial() {
    let root = tempdir("coverage-mega-stubs");
    let h = harness_repo(
        &root,
        |work| {
            for n in 0..20 {
                std::fs::write(
                    work.join(format!("src/f{n}.rs")),
                    format!("fn f{n}() {{}}\n{}", "x".repeat(20 * 1024)),
                )
                .expect("write file");
            }
        },
        |work| {
            for n in 0..20 {
                std::fs::write(
                    work.join(format!("src/f{n}.rs")),
                    format!("fn f{n}() {{ 1 }}\n{}", "y".repeat(20 * 1024)),
                )
                .expect("rewrite file");
            }
            write_main_head(work);
        },
    )
    .await;
    let prep = prep_for(&h).await;
    let visible = visible_set(&prep);
    assert!(
        visible.len() < prep.changed_files.len(),
        "prime trim must stub some files: visible {} of {}",
        visible.len(),
        prep.changed_files.len()
    );
    let mut inp = inputs(&h.cfg);
    inp.use_tools = false;
    let client = FakeClient::laned(
        vec![json_response(FINDING_JSON)],
        vec![json_response(r#"{"findings":[]}"#)],
        vec![json_response(r#"{"findings":[]}"#)],
        vec![verifier_confirmed()],
    );
    let (result, _capture) = run_engine(&client, &prep, &h.tools, &inp)
        .await
        .expect("run publishes");
    let summary = &result.review.as_ref().expect("review").summary;
    assert!(
        summary.contains("**Verdict scope:** partial ("),
        "unread stubs keep partial scope: {summary}"
    );
    assert!(
        summary.contains("unseen"),
        "unseen clause present: {summary}"
    );
}

#[tokio::test]
async fn verbatim_turn_one_partial_tool_reads_stay_clean_scope() {
    let root = tempdir("coverage-verbatim-partial-reads");
    let h = harness_repo(
        &root,
        |work| {
            std::fs::write(work.join("src/extra.rs"), "fn extra() {}\n").expect("write extra");
        },
        |work| {
            std::fs::write(work.join("src/extra.rs"), "fn extra() { 1 }\n").expect("rewrite extra");
            write_main_head(work);
        },
    )
    .await;
    let prep = prep_for(&h).await;
    assert_eq!(prep.changed_files.len(), 2);
    let client = FakeClient::laned(
        vec![
            tool_response("c1", "read_file", r#"{"path":"src/main.rs"}"#),
            json_response(FINDING_JSON),
        ],
        vec![],
        vec![],
        vec![verifier_confirmed()],
    );
    let (result, capture) = run_engine(&client, &prep, &h.tools, &inputs(&h.cfg))
        .await
        .expect("run publishes");
    let summary = &result.review.as_ref().expect("review").summary;
    assert!(
        summary.contains("**Coverage:** 2 of 2 diffs reviewed"),
        "both surviving diffs count: {summary}"
    );
    assert!(
        summary.contains("1 changed file read via tools"),
        "deep-read reports the partial tool read: {summary}"
    );
    assert!(
        summary.contains("**Verdict scope:** clean over the examined set"),
        "verbatim diffs with partial tool reads stay clean: {summary}"
    );
    assert!(
        !summary.contains("**Verdict scope:** partial"),
        "must not claim partial: {summary}"
    );
    let coverage = capture.coverage.as_ref().expect("capture coverage");
    assert_eq!(coverage.diffs_seen, 2);
    assert_eq!(coverage.deep_read_reviewable, 1);
    assert_eq!(coverage.unseen, 0);

    let mut meta_json = serde_json::to_value(&result.meta).expect("meta json");
    meta_json
        .as_object_mut()
        .expect("meta object")
        .remove("coverage");
    let decoded: RunMeta = serde_json::from_value(meta_json).expect("historical meta");
    assert!(decoded.coverage.is_none());

    let mut capture_json = serde_json::to_value(&capture).expect("capture json");
    capture_json
        .as_object_mut()
        .expect("capture object")
        .remove("coverage");
    let decoded_capture: caduceus::review::engine::capture::CaptureRecord =
        serde_json::from_value(capture_json).expect("historical capture");
    assert!(decoded_capture.coverage.is_none());
}

#[tokio::test]
async fn live_file_containing_withheld_phrase_still_credits_deep_read() {
    let root = tempdir("coverage-withheld-phrase");
    let h = harness_repo(
        &root,
        |work| {
            std::fs::write(
                work.join("src/note.rs"),
                "fn note() { /* content withheld */ }\n",
            )
            .expect("write note");
        },
        |work| {
            std::fs::write(
                work.join("src/note.rs"),
                "fn note() { /* content withheld from logs */ }\n",
            )
            .expect("rewrite note");
            write_main_head(work);
        },
    )
    .await;
    let prep = prep_for(&h).await;
    let read = h
        .tools
        .read_file("src/note.rs")
        .await
        .expect("read live file");
    assert!(
        read.text.contains("content withheld"),
        "fixture must contain the withheld phrase: {}",
        read.text
    );
    assert!(!read.withheld, "live file reads are not withheld");
    let diff = h
        .tools
        .file_diff("src/note.rs")
        .await
        .expect("diff live file");
    assert!(
        diff.text.contains("content withheld"),
        "diff must contain the withheld phrase: {}",
        diff.text
    );
    assert!(!diff.withheld, "live file diffs are not withheld");
    let client = FakeClient::laned(
        vec![
            tool_response("c1", "read_file", r#"{"path":"src/note.rs"}"#),
            json_response(FINDING_JSON),
        ],
        vec![],
        vec![],
        vec![verifier_confirmed()],
    );
    let (result, capture) = run_engine(&client, &prep, &h.tools, &inputs(&h.cfg))
        .await
        .expect("run publishes");
    let coverage = result.meta.coverage.expect("structured coverage");
    assert!(
        coverage.deep_read_reviewable >= 1,
        "live file containing the withheld phrase still credits deep-read"
    );
    assert_eq!(
        capture.coverage.as_ref().map(|c| c.deep_read_reviewable),
        Some(coverage.deep_read_reviewable)
    );
}

#[test]
fn dash_prefixed_unseen_path_is_omitted_from_persisted_list() {
    let prep = bundle(vec![
        changed("src/main.rs", 'M', "@@ -1 +1 @@\n-a\n+b\n".to_string()),
        changed("src/-flag.rs", 'M', "@@ -1 +1 @@\n-a\n+b\n".to_string()),
    ]);
    let report = CoverageReport::new(
        &prep,
        &HashSet::new(),
        &HashSet::new(),
        &[("core/correctness".to_string(), "clean")],
        false,
        3,
        false,
        prep.changed_files.len(),
    );
    assert_eq!(report.unseen, 2);
    assert!(
        report.unseen_paths.iter().any(|p| p == "src/-flag.rs"),
        "count-side list keeps the exact unseen path: {:?}",
        report.unseen_paths
    );
    let meta = report.to_meta(None);
    assert_eq!(meta.unseen, 2, "persisted unseen count stays exact");
    assert!(
        meta.unseen_paths.iter().all(|p| p != "src/-flag.rs"),
        "validator-rejected git path must not persist: {:?}",
        meta.unseen_paths
    );
    assert!(
        meta.unseen_paths.iter().any(|p| p == "src/main.rs"),
        "valid unseen path still persists: {:?}",
        meta.unseen_paths
    );
}

#[tokio::test]
async fn unseen_dash_prefixed_git_file_does_not_fail_result_validation() {
    let root = tempdir("coverage-dash-unseen");
    let h = harness_repo(
        &root,
        |work| {
            for i in 0..20 {
                std::fs::write(
                    work.join(format!("src/f{i}.rs")),
                    format!("fn f{i}() {{}}\n"),
                )
                .expect("write filler");
            }
            std::fs::create_dir_all(work.join("src/zdir")).expect("mkdir zdir");
            std::fs::write(work.join("src/zdir/-flag.rs"), "fn flag() {}\n").expect("write flag");
        },
        |work| {
            for i in 0..20 {
                std::fs::write(
                    work.join(format!("src/f{i}.rs")),
                    format!("fn f{i}() {{ /* {} */ }}\n", "x".repeat(20 * 1024)),
                )
                .expect("rewrite filler");
            }
            std::fs::write(
                work.join("src/zdir/-flag.rs"),
                format!("fn flag() {{ /* {} */ }}\n", "y".repeat(20 * 1024)),
            )
            .expect("rewrite flag");
            write_main_head(work);
        },
    )
    .await;
    let prep = prep_for(&h).await;
    assert!(
        prep.changed_files
            .iter()
            .any(|f| f.path == "src/zdir/-flag.rs"),
        "dash-prefixed git path stays reviewable: {:?}",
        prep.changed_files
            .iter()
            .map(|f| f.path.as_str())
            .collect::<Vec<_>>()
    );
    let visible = visible_set(&prep);
    assert!(
        !visible.contains("src/zdir/-flag.rs"),
        "trimmed dash-prefixed file must be unseen so it enters unseen_paths"
    );
    let client = FakeClient::laned(
        vec![json_response(FINDING_JSON)],
        vec![],
        vec![],
        vec![verifier_confirmed()],
    );
    let (result, capture) = run_engine(&client, &prep, &h.tools, &inputs(&h.cfg))
        .await
        .expect("unseen dash-prefixed path must not abort result validation");
    validate_review_result(&result).expect("published result validates");
    let coverage = result.meta.coverage.expect("structured coverage");
    assert!(
        coverage.unseen >= 1,
        "dash-prefixed file stays in the count"
    );
    assert!(
        coverage
            .unseen_paths
            .iter()
            .all(|p| p != "src/zdir/-flag.rs"),
        "persisted unseen_paths omit the validator-rejected git path: {:?}",
        coverage.unseen_paths
    );
    assert_eq!(
        capture.coverage.as_ref().map(|c| c.unseen),
        Some(coverage.unseen)
    );
}
