use std::ffi::OsStr;
use std::path::Path;
use std::process::Stdio;
use std::sync::Mutex;

use tokio::process::Command as TokioCommand;

use super::credentials::{
    create_cred_tmp_dir, write_credential_helper, write_token_file, CredentialFiles,
};
use super::run::{GitRunner, DEFAULT_INHERITED_ALLOWLIST, DENIED_INHERITED_VARS};

impl GitRunner {
    /// Run *f* under umask `0o022` (preserving source executable
    /// bits), restoring `0o077` after; serialized process-wide
    /// because umask is process state. Safe `nix` wrapper, so
    /// no `unsafe` is required.
    pub fn with_worktree_umask<F, T>(f: F) -> T
    where
        F: FnOnce() -> T,
    {
        let _guard = UMASK_MUTEX.lock().expect("umask mutex poisoned");
        let previous = nix::sys::stat::umask(nix::sys::stat::Mode::from_bits_truncate(0o022));
        let result = f();
        nix::sys::stat::umask(previous);
        result
    }
}

/// Process-wide: only `GitRunner` takes it, so concurrent
/// worktree mutations cannot race on umask.
static UMASK_MUTEX: Mutex<()> = Mutex::new(());

/// Build the `git` command with prompt suppression, credential
/// scrubbing, inherited allowlist, and process-group isolation
/// pre-applied, so every entry point shares one environment
/// handling.
///
/// Hardening: ambient config neutralised (`-c
/// core.hooksPath=/dev/null` prepended so hooks can never
/// fire, `GIT_CONFIG_NOSYSTEM=1`,
/// `GIT_CONFIG_GLOBAL=/dev/null` unless explicitly inherited,
/// `GIT_DIR`/`GIT_WORK_TREE` from `cwd`); and, for a `Some`
/// token, a credential-helper broker whose token lives in a
/// per-invocation 0600 file in a daemon-private 0700 dir —
/// never in env, argv, or shared tmp. The returned
/// [`CredentialFiles`] guard deletes files and dir on drop.
pub(crate) fn build_command(
    args: &[&OsStr],
    cwd: Option<&Path>,
    extras: &[String],
    #[cfg(unix)] credential_token: Option<&str>,
    #[cfg(unix)] cred_tmp_root: Option<&Path>,
    credential_username: &str,
) -> (TokioCommand, CredentialFiles) {
    #[cfg(not(unix))]
    let _ = credential_username;
    let mut command = TokioCommand::new("git");
    command.arg("-c");
    command.arg("core.hooksPath=/dev/null");
    // Credential broker via `-c` (must precede the subcommand).
    #[allow(unused_mut)]
    let mut credential_files = CredentialFiles::empty();
    #[cfg(unix)]
    if let Some(token) = credential_token {
        if let Some((dir, dir_fd)) = cred_tmp_root.and_then(create_cred_tmp_dir) {
            // Arm the guard with the dir before writes, so Drop
            // owns cleanup of partials on every path.
            credential_files.dir = Some(dir.clone());
            if let Some(token_path) = write_token_file(token, &dir_fd, &dir) {
                if let Some(helper_path) =
                    write_credential_helper(&token_path, credential_username, &dir_fd, &dir)
                {
                    command.arg("-c");
                    command.arg(format!("credential.helper={}", helper_path.display()));
                    credential_files.files.push(token_path);
                    credential_files.files.push(helper_path);
                }
            }
        }
    }
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    // Drop the daemon environment before re-applying the allowlist so
    // secrets and git override vars cannot leak into the child.
    command.env_clear();
    if let Some(c) = cwd {
        command.current_dir(c);
        // From cwd, so ambient GIT_DIR cannot redirect operations.
        command.env("GIT_DIR", c.join(".git"));
        command.env("GIT_WORK_TREE", c);
    }
    // NOSYSTEM covers only the system file; the global file
    // (~/.gitconfig, XDG) is still read unless GIT_CONFIG_GLOBAL
    // points at /dev/null — a URL-scoped helper there would
    // shadow the `-c credential.helper` broker and private
    // fetches would present the wrong credential. An explicitly
    // inherited GIT_CONFIG_GLOBAL is operator intent (like PATH
    // or HOME) and is respected; only the implicit read is off.
    command.env("GIT_CONFIG_NOSYSTEM", "1");
    match std::env::var_os("GIT_CONFIG_GLOBAL") {
        Some(value) if !value.is_empty() => {
            command.env("GIT_CONFIG_GLOBAL", value);
        }
        _ => {
            command.env("GIT_CONFIG_GLOBAL", "/dev/null");
        }
    }
    // Own process-group leader, so timeout/cancel can SIGKILL
    // the whole group. `process_group(0)` is the safe-API
    // equivalent of `setsid()` (pgid = child PID); tokio exposes
    // it as an inherent Unix-only method, respecting forbid(unsafe).
    #[cfg(unix)]
    {
        command.process_group(0);
    }
    // Git must fail loudly on a would-be prompt instead of
    // hanging; the daemon never presents credentials.
    command.env("GIT_TERMINAL_PROMPT", "0");
    // Allowlist on top of the empty default: keep only
    // whitelisted names (defaults are the documented baseline).
    for name in DEFAULT_INHERITED_ALLOWLIST {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
    // LC_* besides LC_ALL still affect git's locale-sensitive output.
    for (key, value) in std::env::vars_os() {
        let Some(name) = key.to_str() else {
            continue;
        };
        if name.starts_with("LC_") {
            command.env(name, value);
        }
    }
    for name in extras {
        if DENIED_INHERITED_VARS.contains(&name.as_str()) {
            continue;
        }
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
    // Belt-and-suspenders: extras and LC_* must never restore a
    // denied credential name after the allowlist is applied.
    for name in DENIED_INHERITED_VARS {
        command.env_remove(name);
    }
    (command, credential_files)
}

#[cfg(unix)]
pub(crate) fn kill_group(pid: Option<u32>) {
    let Some(pid) = pid else { return };
    // Errors (already gone, denied) are swallowed: the caller
    // returns timeout/cancel regardless. `killpg` is the safe
    // equivalent of `kill(-pid, SIGKILL)`.
    use nix::sys::signal::{killpg, Signal};
    use nix::unistd::Pid;
    let _ = killpg(Pid::from_raw(pid as i32), Signal::SIGKILL);
}

#[cfg(not(unix))]
pub(crate) fn kill_group(_pid: Option<u32>) {
    // Daemon refuses to start on non-Unix; stub for completeness.
}
