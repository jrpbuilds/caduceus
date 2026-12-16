//! Direct pin for the capped raw runner (early-review B2):
//! stdout is bounded DURING the read — stored bytes stop at
//! the cap, the child still runs to completion (the drain
//! discards past the cap instead of blocking), and the
//! truncation flag reports it. Read-then-classify callers
//! cannot pass this: pre-fix the runner stored everything.

use caduceus::config::Config;
use caduceus::worktree::GitRunner;
#[path = "../fixtures/mod.rs"]
mod fixtures;

use fixtures::tempdir;
use std::path::Path;
use std::process::Command;

fn git(dir: &Path, args: &[&str]) {
    let mut cmd = Command::new("git");
    cmd.current_dir(dir).args(args);
    // T-m3 env isolation: ambient global config must not leak
    // identity/signing behaviour into the fixture repo.
    cmd.env_remove("GIT_CONFIG_GLOBAL")
        .env_remove("GIT_CONFIG_SYSTEM")
        .env_remove("GIT_CONFIG_COUNT");
    let output = cmd.output().expect("spawn git");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn commit_all(dir: &Path) {
    git(dir, &["add", "-A"]);
    git(
        dir,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=t@t",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-q",
            "-m",
            "c",
        ],
    );
}

#[tokio::test]
async fn capped_runner_bounds_stdout_during_read_and_child_completes() {
    let root = tempdir("runner-capped");
    let work = root.join("work");
    std::fs::create_dir_all(&work).expect("mkdir work");
    git(&work, &["init", "-q", "-b", "main"]);
    // 100_000 bytes of stdout for the capped read.
    let big = "0123456789".repeat(10_000);
    std::fs::write(work.join("big.txt"), &big).expect("write big");
    std::fs::write(work.join("small.txt"), "tiny\n").expect("write small");
    commit_all(&work);

    let mut cfg = Config::test_defaults(&root);
    cfg.repo_storage_root = root.join("repos");
    cfg.git_timeout_seconds = 30;
    let runner = GitRunner::new(&cfg);
    let dir = work.to_string_lossy().to_string();

    let capped = runner
        .run_args_raw_capped(
            "test-capped-cat",
            ["-C", &dir, "show", "HEAD:big.txt"],
            4096,
        )
        .await
        .expect("capped run completes");
    assert_eq!(capped.stdout.len(), 4096, "stored bytes stop at the cap");
    assert!(capped.stdout_truncated, "truncation is flagged");
    assert_eq!(
        capped.status,
        Some(0),
        "child ran to completion, not killed"
    );
    assert!(!capped.timed_out);

    let full = runner
        .run_args_raw_capped(
            "test-roomy-cat",
            ["-C", &dir, "show", "HEAD:big.txt"],
            1_000_000,
        )
        .await
        .expect("roomy run completes");
    assert_eq!(full.stdout.len(), big.len());
    assert!(!full.stdout_truncated);

    let small = runner
        .run_args_raw_capped(
            "test-small-cat",
            ["-C", &dir, "show", "HEAD:small.txt"],
            4096,
        )
        .await
        .expect("small run completes");
    assert_eq!(small.stdout, b"tiny\n");
    assert!(!small.stdout_truncated);
}
