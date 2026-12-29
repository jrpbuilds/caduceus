use std::path::Path;
use std::process::Command;

#[path = "git_command.rs"]
mod git_command;
pub use git_command::run_command;

fn init_main(path: &Path) -> (String, String) {
    run_command(Command::new("git").arg("init").arg("--bare").arg(path));
    run_command(Command::new("git").current_dir(path).args([
        "symbolic-ref",
        "HEAD",
        "refs/heads/main",
    ]));
    let output = Command::new("git")
        .current_dir(path)
        .args(["hash-object", "-w", "-t", "tree", "/dev/null"])
        .output()
        .expect("hash-object");
    let tree = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let output = Command::new("git")
        .current_dir(path)
        .args(["commit-tree", &tree, "-m", "initial"])
        .output()
        .expect("commit-tree");
    let commit_a = String::from_utf8_lossy(&output.stdout).trim().to_string();
    run_command(Command::new("git").current_dir(path).args([
        "update-ref",
        "refs/heads/main",
        &commit_a,
    ]));
    (commit_a, tree)
}

pub fn init_bare_remote(path: &Path) -> String {
    init_main(path).0
}

/// Returns main and its child on feature. Deleting feature leaves the child unreachable for GC.
pub fn init_bare_remote_with_feature(path: &Path) -> (String, String) {
    let (commit_a, tree) = init_main(path);
    let output = Command::new("git")
        .current_dir(path)
        .args(["commit-tree", &tree, "-p", &commit_a, "-m", "feature"])
        .output()
        .expect("commit-tree feature");
    let commit_b = String::from_utf8_lossy(&output.stdout).trim().to_string();
    run_command(Command::new("git").current_dir(path).args([
        "update-ref",
        "refs/heads/feature",
        &commit_b,
    ]));
    (commit_a, commit_b)
}

pub fn sorted_show_refs(git_dir: &Path) -> Vec<String> {
    let output = Command::new("git")
        .current_dir(git_dir)
        .args(["show-ref"])
        .output()
        .expect("show-ref");
    assert!(
        output.status.success(),
        "show-ref failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let mut refs: Vec<String> = String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(|line| line.to_string())
        .collect();
    refs.sort();
    refs
}

pub fn git_out(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap_or_else(|err| panic!("git {args:?}: {err}"));
    assert!(
        out.status.success(),
        "git {args:?} failed: stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}
