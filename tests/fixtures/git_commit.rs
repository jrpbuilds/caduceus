//! Fixture writes clear selected Git config variables. Eval also clears slot 1.
//! Git can still read system and global files and inherit author and committer overrides.
//! The final HEAD lookup inherits the caller's environment.

use std::path::Path;
use std::process::Command;

#[path = "git_command.rs"]
mod git_command;

pub fn run_command(cmd: &mut Command) {
    cmd.env_remove("GIT_CONFIG_GLOBAL")
        .env_remove("GIT_CONFIG_SYSTEM")
        .env_remove("GIT_CONFIG_COUNT")
        .env_remove("GIT_CONFIG_KEY_0")
        .env_remove("GIT_CONFIG_VALUE_0");
    git_command::run_command(cmd);
}

pub fn run_eval_command(cmd: &mut Command) {
    cmd.env_remove("GIT_CONFIG_GLOBAL")
        .env_remove("GIT_CONFIG_SYSTEM")
        .env_remove("GIT_CONFIG_COUNT")
        .env_remove("GIT_CONFIG_KEY_0")
        .env_remove("GIT_CONFIG_KEY_1")
        .env_remove("GIT_CONFIG_VALUE_0")
        .env_remove("GIT_CONFIG_VALUE_1");
    git_command::run_command(cmd);
}

pub fn commit_all(dir: &Path, message: &str) -> String {
    commit(dir, message, run_command, &[])
}

pub fn commit_eval(dir: &Path, message: &str) -> String {
    commit(dir, message, run_eval_command, &[])
}

pub fn commit_eval_allow_empty(dir: &Path, message: &str) -> String {
    commit(dir, message, run_eval_command, &["--allow-empty"])
}

fn commit(dir: &Path, message: &str, run: fn(&mut Command), extra: &[&str]) -> String {
    run(Command::new("git").current_dir(dir).args(["add", "-A"]));
    run(Command::new("git")
        .current_dir(dir)
        .args([
            "-c",
            "user.name=Test",
            "-c",
            "user.email=t@t",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-q",
        ])
        .args(extra)
        .args(["-m", message]));
    let output = Command::new("git")
        .current_dir(dir)
        .args(["rev-parse", "HEAD"])
        .output()
        .expect("rev-parse");
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}
