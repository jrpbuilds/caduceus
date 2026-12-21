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
    /// Switch the process-wide umask to `0o022` for worktree
    /// mutations (preserving source-file executable bits), execute
    /// the closure, then restore `0o077`. The operation is serialized
    /// via a process-wide [`Mutex`] to prevent races with other
    /// threads.
    ///
    /// Uses [`nix::sys::stat::umask`] which is a safe wrapper
    /// around the POSIX `umask(2)` call — no `unsafe` required.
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

/// Process-wide umask guard. Only the `GitRunner` acquires this
/// mutex, ensuring that concurrent worktree mutations do not
/// race on the process-level umask.
static UMASK_MUTEX: Mutex<()> = Mutex::new(());

/// Build a `tokio::process::Command` for the supplied `git`
/// arguments with the runner's prompt-suppression, credential
/// scrubbing, inherited allowlist, process-group isolation,
/// ambient-config neutralisation, and credential-broker env
/// pre-applied. Centralised so every entry point (run / run_in
/// / run_in_raw / git_string) shares the same environment-
/// handling logic.
///
/// The following hardening is applied:
/// * Ambient config neutralisation: `-c core.hooksPath=/dev/null`
///   (prepended so hooks can never fire), `GIT_CONFIG_NOSYSTEM=1`
///   (env, suppressing system gitconfig),
///   `GIT_CONFIG_GLOBAL=/dev/null` (env, suppressing user/XDG
///   gitconfig — NOSYSTEM alone leaves `~/.gitconfig` readable,
///   and a URL-scoped helper there shadows the broker below;
///   an explicitly inherited `GIT_CONFIG_GLOBAL` is operator
///   intent and is respected),
///   `GIT_DIR`/`GIT_WORK_TREE` set from `cwd` (discarding
///   ambient repo pointers).
/// * Credential broker: when *credential_token* is `Some`, a
///   credential-helper script is installed via
///   `-c credential.helper=…` (before user args) that reads the
///   token from a per-invocation 0600 file inside a
///   daemon-private 0700 directory under *cred_tmp_root*
///   (`<state_dir>/cred-tmp/<ulid>/`, #786), so the token
///   never appears in environment variables or command-line
///   arguments and never lands in the shared temp dir. The
///   returned [`CredentialFiles`] guard deletes the files
///   and the directory when dropped after the git child
///   exits.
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
    // Prepend `-c core.hooksPath=/dev/null` BEFORE user args so
    // hooks can never fire.
    command.arg("-c");
    command.arg("core.hooksPath=/dev/null");
    // Credential broker: install the token-file-backed helper
    // via command-line config (also before user args; git
    // requires `-c` before the subcommand).
    #[allow(unused_mut)]
    let mut credential_files = CredentialFiles::empty();
    #[cfg(unix)]
    if let Some(token) = credential_token {
        if let Some(dir) = cred_tmp_root.and_then(create_cred_tmp_dir) {
            // Arm the guard with the directory before any
            // writes, so Drop owns cleanup on every path —
            // including partial files a failed write leaves
            // behind (LOW-1).
            credential_files.dir = Some(dir.clone());
            if let Some(token_path) = write_token_file(token, &dir) {
                if let Some(helper_path) =
                    write_credential_helper(&token_path, credential_username, &dir)
                {
                    command.arg("-c");
                    command.arg(format!("credential.helper={}", helper_path.display()));
                    credential_files.files.push(token_path);
                    credential_files.files.push(helper_path);
                }
                // None: guard owns dir + partials; Drop cleans up.
            }
            // None: guard owns dir + partial token file.
        }
    }
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if let Some(c) = cwd {
        command.current_dir(c);
        // Set GIT_DIR / GIT_WORK_TREE from the cwd so ambient
        // GIT_DIR env vars cannot redirect operations.
        command.env("GIT_DIR", c.join(".git"));
        command.env("GIT_WORK_TREE", c);
    }
    // Suppress system/user level config so no ambient
    // credential helper or hook can influence the operation.
    // NOSYSTEM covers only the system file; the global file
    // (~/.gitconfig and the XDG file) is still read unless
    // GIT_CONFIG_GLOBAL points at /dev/null — a URL-scoped
    // helper there shadows the `-c credential.helper` broker
    // above and private fetches present the wrong
    // credential (#763). An explicitly inherited
    // GIT_CONFIG_GLOBAL is operator/harness intent (the
    // daemon environment is operator-controlled, like PATH
    // or HOME) and is respected; only the implicit default
    // read is neutralised.
    command.env("GIT_CONFIG_NOSYSTEM", "1");
    if std::env::var_os("GIT_CONFIG_GLOBAL")
        .map(|value| value.is_empty())
        .unwrap_or(true)
    {
        command.env("GIT_CONFIG_GLOBAL", "/dev/null");
    }
    // Process-group isolation: every git subprocess runs as
    // its own process-group leader so the runner can broadcast
    // SIGKILL/SIGTERM to the whole group on timeout /
    // cancellation. `process_group(0)` is the safe-API
    // equivalent of `setsid()` (the child pgid is set to its
    // own PID). `tokio::process::Command` exposes this as an
    // inherent Unix-only method, so the crate's `#![forbid
    // (unsafe_code)]` is respected.
    #[cfg(unix)]
    {
        command.process_group(0);
    }
    // Prompt suppression: the daemon never presents
    // credentials. If git would prompt the user (e.g. SSH
    // passphrase, missing credential helper), it must fail
    // loudly instead of hanging.
    command.env("GIT_TERMINAL_PROMPT", "0");
    // Scrub the daemon-side credential variables *before*
    // applying the allowlist. The runner never wants these to
    // reach git's credential subsystem.
    for name in DENIED_INHERITED_VARS {
        command.env_remove(name);
    }
    // Apply the explicit inherited allowlist on top of the
    // empty default so we keep only what the runner
    // whitelists. Default names are the canonical baseline
    // (PATH, HOME, …) the contract documents.
    for name in DEFAULT_INHERITED_ALLOWLIST {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
    for name in extras {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
    (command, credential_files)
}

#[cfg(unix)]
pub(crate) fn kill_group(pid: Option<u32>) {
    let Some(pid) = pid else { return };
    // `nix::sys::signal::killpg` is the safe equivalent of
    // `kill(-pid, SIGKILL)`. Errors (process already gone,
    // permission denied) are intentionally swallowed — by the
    // time we hit this path the runner is going to return a
    // timeout/cancellation regardless.
    use nix::sys::signal::{killpg, Signal};
    use nix::unistd::Pid;
    let _ = killpg(Pid::from_raw(pid as i32), Signal::SIGKILL);
}

#[cfg(not(unix))]
pub(crate) fn kill_group(_pid: Option<u32>) {
    // The daemon refuses to start on non-Unix; the runner
    // exists for completeness.
}
