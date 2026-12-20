use std::ffi::{OsStr, OsString};
use std::fmt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::process::Command as TokioCommand;

use crate::github::client::client_core::app_provider_from_config;
use crate::github::AuthProvider;
use crate::infra::config::Config;
use crate::infra::error::{scrub, CaduceusError, CaduceusResult};
use crate::review::RepositoryId;

// GitRunner — the single entry point for every git subprocess.

/// Cap on captured stdout/stderr per invocation. The runner truncates
/// anything longer than this and appends a `...<truncated N bytes>`
/// marker so the caller still sees the tail of the failure.
pub const GIT_OUTPUT_BYTE_CAP: usize = 32 * 1024;

/// Default per-invocation timeout fallback when the configuration
/// carries a zero. The contract requires `git_timeout_seconds > 0`,
/// but the runner is robust to operator misconfiguration.
const DEFAULT_GIT_TIMEOUT_SECONDS: u64 = 300;

/// Variables the runner scrubs from the inherited environment
/// before launching any git subprocess. These are the canonical
/// GitHub-credential names from the worker-result contract in
/// `src/worker/worker_contract.rs`. The daemon never injects
/// these into the child; the daemon also actively removes them
/// from the inherited environment so a misconfigured credential
/// helper can't surface them via `git credential fill`.
pub const DENIED_INHERITED_VARS: &[&str] = &[
    "GITHUB_TOKEN",
    "CADUCEUS_GITHUB_TOKEN",
    "GH_TOKEN",
    "CADUCEUS_GITHUB_APP_PRIVATE_KEY",
];

/// Default variables preserved across `env_clear()` when the
/// daemon spawns a git subprocess. The runner intentionally keeps
/// this list narrow: git needs `PATH` (and on Linux `HOME` for
/// SSH agent and credential helpers); everything else is
/// opt-in via the explicit allowlist.
pub const DEFAULT_INHERITED_ALLOWLIST: &[&str] =
    &["PATH", "HOME", "USER", "LANG", "LC_ALL", "TERM", "TMPDIR"];

/// Outcome of one git subprocess invocation that preserves raw
/// stdout bytes (for NUL-delimited `-z` output). Structurally
/// identical to [`GitOutput`] but keeps the raw `Vec<u8>` instead
/// of converting via `String::from_utf8_lossy`. Callers that need
/// NUL-byte splitting use this variant.
#[derive(Clone, Debug)]
pub struct GitOutputRaw {
    /// Raw stdout bytes (bounded only when the caller used a
    /// capped variant) — the caller splits on NUL
    /// before text-processing.
    pub stdout: Vec<u8>,
    /// True when stdout exceeded the caller's byte cap: only the
    /// first `stdout.len()` bytes are stored; the rest was
    /// drained and discarded so the child never blocks (B2).
    pub stdout_truncated: bool,
    /// Captured stderr (redacted of any credential substrings,
    /// bounded by [`GIT_OUTPUT_BYTE_CAP`] with a truncation
    /// marker).
    pub stderr: String,
    /// Process exit status. `None` when the process was killed by
    /// a signal (e.g. our SIGKILL on timeout).
    pub status: Option<i32>,
    /// True when the invocation hit the configured
    /// `git_timeout_seconds` ceiling and the runner had to
    /// broadcast SIGKILL to the process group.
    pub timed_out: bool,
    /// True when the runner was cancelled via the shared
    /// [`GitRunner::cancel`] mechanism.
    pub cancelled: bool,
}

/// Outcome of one git subprocess invocation. The runner always
/// returns this struct (never panics) so the caller can branch on
/// `timed_out` / `cancelled` rather than guessing from exit codes.
#[derive(Clone, Debug)]
pub struct GitOutput {
    /// Captured stdout (UTF-8 lossy converted), bounded by
    /// [`GIT_OUTPUT_BYTE_CAP`] with a truncation marker.
    pub stdout: String,
    /// Captured stderr (redacted of any credential substrings,
    /// bounded by [`GIT_OUTPUT_BYTE_CAP`] with a truncation
    /// marker).
    pub stderr: String,
    /// Process exit status. `None` when the process was killed by
    /// a signal (e.g. our SIGKILL on timeout).
    pub status: Option<i32>,
    /// True when the invocation hit the configured
    /// `git_timeout_seconds` ceiling and the runner had to
    /// broadcast SIGKILL to the process group.
    pub timed_out: bool,
    /// True when the runner was cancelled via the shared
    /// [`GitRunner::cancel`] mechanism.
    pub cancelled: bool,
}

/// Shared git runner. Built from a [`Config`] once per process and
/// cloned cheaply (an `Arc` inside). Every git subprocess the
/// daemon launches goes through [`GitRunner::run`].
#[derive(Clone, Debug)]
pub struct GitRunner {
    inner: Arc<GitRunnerInner>,
}

struct GitRunnerInner {
    timeout: Duration,
    env_allowlist: Vec<String>,
    /// Seeded PAT for the credential helper. When set,
    /// `build_command` installs a helper script via
    /// `-c credential.helper=…` that reads the PAT from a
    /// per-invocation token file. `None` when no PAT is
    /// available (e.g. public repo or non-Unix fallback). The
    /// token lives in memory only (redacted in `Debug`); the
    /// on-disk file exists solely for the duration of one git
    /// invocation.
    #[cfg(unix)]
    seeded_token: Option<String>,
    /// Daemon-private root for per-invocation credential
    /// temp dirs (`<state_dir>/cred-tmp/<ulid>/`, 0700,
    /// #786): the token file and helper script live there
    /// for one invocation instead of the shared temp dir.
    #[cfg(unix)]
    state_dir: PathBuf,
    /// GitHub App provider built from a configured `github_app`
    /// block, when present. Repo-aware invocations
    /// ([`GitRunner::run_args_with_repo_credential`]) resolve a
    /// per-installation `(username, token)` through it and feed
    /// a fresh per-invocation token file; `None` keeps the
    /// seeded-PAT broker behaviour above — unless
    /// `app_configured` is set (block present but provider
    /// construction failed), in which case repo-credential
    /// invocations fail closed with no credential at all.
    app_provider: Option<Arc<dyn AuthProvider>>,
    /// Whether a `github_app` block is configured, independent
    /// of whether the provider could be constructed. Lets
    /// repo-credential invocations distinguish "no App auth"
    /// (seeded broker) from "App auth configured but broken"
    /// (deny — never fall back to the seeded PAT).
    app_configured: bool,
    /// Atomic flag flipped by [`GitRunner::cancel`]. Every
    /// in-flight `run` checks the flag before returning so the
    /// daemon's SIGINT/SIGTERM handler can tear down pending git
    /// calls without waiting for the timeout to elapse.
    cancelled: Arc<AtomicBool>,
}

impl fmt::Debug for GitRunnerInner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut dbg = f.debug_struct("GitRunnerInner");
        dbg.field("timeout", &self.timeout)
            .field("env_allowlist", &self.env_allowlist);
        #[cfg(unix)]
        dbg.field(
            "seeded_token",
            &self.seeded_token.as_ref().map(|_| "[redacted]"),
        );
        #[cfg(unix)]
        dbg.field("state_dir", &self.state_dir);
        dbg.field("app_provider", &self.app_provider)
            .field("app_configured", &self.app_configured)
            .field("cancelled", &self.cancelled)
            .finish()
    }
}

impl GitRunner {
    /// Build a runner from the daemon [`Config`].
    pub fn new(cfg: &Config) -> Self {
        Self::with_allowlist(
            cfg,
            DEFAULT_INHERITED_ALLOWLIST
                .iter()
                .map(|s| s.to_string())
                .collect(),
        )
    }

    /// Build a runner that, on top of the default inherited-env
    /// allowlist, also preserves every name in *extras*. Tests
    /// use this to thread through names the production runner
    /// would otherwise strip.
    pub fn with_allowlist(cfg: &Config, extras: Vec<String>) -> Self {
        let timeout_seconds = if cfg.git_timeout_seconds == 0 {
            DEFAULT_GIT_TIMEOUT_SECONDS
        } else {
            cfg.git_timeout_seconds
        };
        // Reap credential temp dirs orphaned by a killed
        // predecessor (#834): Drop cannot run under SIGKILL, so
        // a mid-invocation kill leaves a live token file at rest.
        // Age-gated (2× git timeout + 60s) so a runner constructed
        // while another invocation is live in this process can
        // never reap its broker dir. Best-effort: never fails
        // construction. Assumes this runner's timeout ≥ any live
        // invocation's — true in the single-config production
        // process, where every runner derives from the same Config.
        #[cfg(unix)]
        {
            let max_age = Duration::from_secs(timeout_seconds.saturating_mul(2).saturating_add(60));
            reap_stale_cred_tmp(&cfg.state_dir, max_age);
        }
        // Retain the seeded PAT (when configured) for
        // `build_command`'s per-invocation credential helper.
        #[cfg(unix)]
        let seeded_token = cfg.github_token.clone();
        let app_provider = app_provider_from_config(cfg);
        let app_configured = cfg.github_app.is_some();
        Self {
            inner: Arc::new(GitRunnerInner {
                timeout: Duration::from_secs(timeout_seconds),
                env_allowlist: extras,
                #[cfg(unix)]
                seeded_token,
                #[cfg(unix)]
                state_dir: cfg.state_dir.clone(),
                app_provider,
                app_configured,
                cancelled: Arc::new(AtomicBool::new(false)),
            }),
        }
    }

    /// Cancel every git invocation currently in flight. Idempotent
    /// and thread-safe.
    pub fn cancel(&self) {
        self.inner.cancelled.store(true, Ordering::SeqCst);
    }

    /// Reset the cancel flag so the runner can be reused after a
    /// previous cancellation. Tests use this; production code
    /// typically builds one runner per daemon process and never
    /// resets.
    pub fn reset_cancel(&self) {
        self.inner.cancelled.store(false, Ordering::SeqCst);
    }

    /// True when the runner has been asked to cancel.
    pub fn is_cancelled(&self) -> bool {
        self.inner.cancelled.load(Ordering::SeqCst)
    }

    /// Run `git` with the supplied args. The `operation` label is
    /// embedded in any timeout/error variant so the structured log
    /// stream can attribute failures.
    pub async fn run(&self, operation: &'static str, args: &[&OsStr]) -> CaduceusResult<GitOutput> {
        self.run_in(
            &Config::test_defaults(Path::new("/tmp")),
            operation,
            args,
            None,
        )
        .await
    }

    /// Run `git` with the supplied args inside *cwd*. Tests use this
    /// overload so they can pin the working directory; the
    /// single-argument form runs in the daemon's default cwd
    /// (irrelevant for repo-relative git commands but useful as
    /// a default).
    pub async fn run_in(
        &self,
        _cfg: &Config,
        operation: &'static str,
        args: &[&OsStr],
        cwd: Option<&Path>,
    ) -> CaduceusResult<GitOutput> {
        self.run_in_inner(operation, args, cwd, InvocationCredential::Seeded)
            .await
    }

    /// Run `git` with a credential resolved for `repo` through
    /// the configured GitHub App provider (per-installation
    /// token, fresh token file per invocation, provider
    /// username). Without an App provider this is exactly
    /// [`GitRunner::run`] (seeded-PAT broker). With one, a repo
    /// whose token cannot be resolved runs with no broker
    /// credential at all — never the seeded token (fail-closed
    /// across auth modes).
    pub async fn run_with_repo_credential(
        &self,
        operation: &'static str,
        args: &[&OsStr],
        repo: &RepositoryId,
    ) -> CaduceusResult<GitOutput> {
        let Some(provider) = &self.inner.app_provider else {
            // No provider: either no `github_app` block is
            // configured (seeded broker — the pre-App behaviour)
            // or the block is configured but the provider could
            // not be constructed (PEM load / key parse failure).
            // The latter fails closed with no credential at all:
            // the documented contract is no PAT fallback when
            // App auth is configured but broken.
            let credential = if self.inner.app_configured {
                InvocationCredential::Denied
            } else {
                InvocationCredential::Seeded
            };
            return self.run_in_inner(operation, args, None, credential).await;
        };
        let token = provider.bearer_for_repo(repo).await;
        let username = provider.git_username().unwrap_or("token");
        match token {
            None => {
                self.run_in_inner(operation, args, None, InvocationCredential::Denied)
                    .await
            }
            Some(token) => {
                #[cfg(unix)]
                {
                    let credential = InvocationCredential::Provided {
                        token: &token,
                        username,
                    };
                    self.run_in_inner(operation, args, None, credential).await
                }
                #[cfg(not(unix))]
                {
                    let _ = &token;
                    self.run_in_inner(operation, args, None, InvocationCredential::Denied)
                        .await
                }
            }
        }
    }

    async fn run_in_inner(
        &self,
        operation: &'static str,
        args: &[&OsStr],
        cwd: Option<&Path>,
        credential: InvocationCredential<'_>,
    ) -> CaduceusResult<GitOutput> {
        self.reset_cancel();
        #[cfg(unix)]
        let credential_token: Option<&str> = match &credential {
            InvocationCredential::Seeded => self.inner.seeded_token.as_deref(),
            InvocationCredential::Provided { token, .. } => Some(token),
            InvocationCredential::Denied => None,
        };
        let credential_username = match &credential {
            #[cfg(unix)]
            InvocationCredential::Provided { username, .. } => *username,
            _ => "token",
        };
        let (mut command, _credential_files) = build_command(
            args,
            cwd,
            &self.inner.env_allowlist,
            #[cfg(unix)]
            credential_token,
            #[cfg(unix)]
            Some(self.inner.state_dir.as_path()),
            credential_username,
        );
        let timeout = self.inner.timeout;
        let cancelled = Arc::clone(&self.inner.cancelled);

        let child = match command.spawn() {
            Ok(child) => child,
            Err(err) => {
                return Err(CaduceusError::Git {
                    operation,
                    stderr: scrub(&format!("spawn: {err}")),
                });
            }
        };

        let result = match await_git_child(child, timeout, cancelled).await {
            Ok(output) => Ok(GitOutput {
                stdout: cap_text(&output.stdout),
                stderr: redact_and_cap(&output.stderr),
                status: output.status.code(),
                timed_out: false,
                cancelled: false,
            }),
            Err(Outcome::Cancelled) => Ok(GitOutput {
                stdout: String::new(),
                stderr: String::new(),
                status: None,
                timed_out: false,
                cancelled: true,
            }),
            Err(Outcome::TimedOut) => Ok(GitOutput {
                stdout: String::new(),
                stderr: format!("timed out after {}s", timeout.as_secs()),
                status: None,
                timed_out: true,
                cancelled: false,
            }),
            Err(Outcome::Error(err)) => Err(CaduceusError::Git {
                operation,
                stderr: scrub(&format!("wait: {err}")),
            }),
        };
        result
    }

    /// Run `git` with the supplied args and return raw stdout bytes
    /// (uncapped, un-lossy-converted). Callers use this for `-z`
    /// (NUL-delimited) commands that need byte-level splitting.
    /// The wait-loop, timeout, cancellation, env-scrubbing, and
    /// process-group isolation are identical to [`run_in`].
    pub async fn run_in_raw(
        &self,
        _cfg: &Config,
        operation: &'static str,
        args: &[&OsStr],
        cwd: Option<&Path>,
    ) -> CaduceusResult<GitOutputRaw> {
        self.run_in_raw_inner(operation, args, cwd, None).await
    }

    /// Owner-free variant of [`run_in_raw`] for callers that hold no
    /// `Config` (the bare-mirror reader helpers). Same wait-loop,
    /// timeout, cancellation, and env-scrubbing.
    pub async fn run_args_raw<I, S>(
        &self,
        operation: &'static str,
        args: I,
    ) -> CaduceusResult<GitOutputRaw>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let owned: Vec<OsString> = args
            .into_iter()
            .map(|arg| arg.as_ref().to_os_string())
            .collect();
        let borrowed: Vec<&OsStr> = owned.iter().map(OsString::as_os_str).collect();
        self.run_in_raw_inner(operation, &borrowed, None, None)
            .await
    }

    /// Capped owner-free raw variant (B2): stdout is stored only
    /// up to `cap` bytes; the runner keeps draining past the cap
    /// and reports `stdout_truncated`, so adversarial output can
    /// neither OOM the daemon nor deadlock the child on a full
    /// pipe.
    pub async fn run_args_raw_capped<I, S>(
        &self,
        operation: &'static str,
        args: I,
        cap: usize,
    ) -> CaduceusResult<GitOutputRaw>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let owned: Vec<OsString> = args
            .into_iter()
            .map(|arg| arg.as_ref().to_os_string())
            .collect();
        let borrowed: Vec<&OsStr> = owned.iter().map(OsString::as_os_str).collect();
        self.run_in_raw_inner(operation, &borrowed, None, Some(cap))
            .await
    }

    async fn run_in_raw_inner(
        &self,
        operation: &'static str,
        args: &[&OsStr],
        cwd: Option<&Path>,
        stdout_cap: Option<usize>,
    ) -> CaduceusResult<GitOutputRaw> {
        self.reset_cancel();
        let (mut command, _credential_files) = build_command(
            args,
            cwd,
            &self.inner.env_allowlist,
            #[cfg(unix)]
            self.inner.seeded_token.as_deref(),
            #[cfg(unix)]
            Some(self.inner.state_dir.as_path()),
            "token",
        );
        let timeout = self.inner.timeout;
        let cancelled = Arc::clone(&self.inner.cancelled);

        let child = match command.spawn() {
            Ok(child) => child,
            Err(err) => {
                return Err(CaduceusError::Git {
                    operation,
                    stderr: scrub(&format!("spawn: {err}")),
                });
            }
        };

        let result = match await_git_child_capped(child, timeout, cancelled, stdout_cap).await {
            Ok((output, truncated)) => Ok(GitOutputRaw {
                stdout: output.stdout,
                stdout_truncated: truncated,
                stderr: redact_and_cap(&output.stderr),
                status: output.status.code(),
                timed_out: false,
                cancelled: false,
            }),
            Err(Outcome::Cancelled) => Ok(GitOutputRaw {
                stdout: Vec::new(),
                stdout_truncated: false,
                stderr: String::new(),
                status: None,
                timed_out: false,
                cancelled: true,
            }),
            Err(Outcome::TimedOut) => Ok(GitOutputRaw {
                stdout: Vec::new(),
                stdout_truncated: false,
                stderr: format!("timed out after {}s", timeout.as_secs()),
                status: None,
                timed_out: true,
                cancelled: false,
            }),
            Err(Outcome::Error(err)) => Err(CaduceusError::Git {
                operation,
                stderr: scrub(&format!("wait: {err}")),
            }),
        };
        result
    }

    /// Convenience: run a git command with [`OsStr`] literals.
    /// Equivalent to `run(operation, args)` for stringly-typed
    /// callers.
    pub async fn run_args<I, S>(
        &self,
        operation: &'static str,
        args: I,
    ) -> CaduceusResult<GitOutput>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let owned: Vec<std::ffi::OsString> =
            args.into_iter().map(|s| s.as_ref().to_owned()).collect();
        let borrowed: Vec<&OsStr> = owned.iter().map(|s| s.as_os_str()).collect();
        self.run(operation, &borrowed).await
    }

    /// Owner-free variant of [`GitRunner::run_args`] that resolves
    /// the git credential for `repo` (see
    /// [`GitRunner::run_with_repo_credential`]). Credentialed
    /// fetch paths (mirrors) use this so App installation tokens
    /// reach git transport with the correct username.
    pub async fn run_args_with_repo_credential<I, S>(
        &self,
        operation: &'static str,
        args: I,
        repo: &RepositoryId,
    ) -> CaduceusResult<GitOutput>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let owned: Vec<std::ffi::OsString> =
            args.into_iter().map(|s| s.as_ref().to_owned()).collect();
        let borrowed: Vec<&OsStr> = owned.iter().map(|s| s.as_os_str()).collect();
        self.run_with_repo_credential(operation, &borrowed, repo)
            .await
    }

    /// Expose the runner's configured timeout. Tests use this to
    /// drive the timeout-cancellation case deterministically.
    pub fn timeout(&self) -> Duration {
        self.inner.timeout
    }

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

enum Outcome {
    Cancelled,
    TimedOut,
    Error(std::io::Error),
}

/// Await one git child, draining stdout/stderr CONCURRENTLY with the
/// wait loop.
///
/// The pipes are handed to two spawned reader tasks before the loop
/// starts. Reading only AFTER the child exits deadlocks once the
/// child's output exceeds the pipe buffer (~64 KiB on Linux): the
/// child blocks on write while the parent blocks on `try_wait`
/// returning `None` — the oversized-review-diff finding surfaced by
///. Draining concurrently also lets the timeout/cancel
/// paths reap promptly (kill closes the write ends → readers EOF).
async fn await_git_child(
    child: tokio::process::Child,
    timeout: Duration,
    cancelled: Arc<AtomicBool>,
) -> Result<std::process::Output, Outcome> {
    await_git_child_capped(child, timeout, cancelled, None)
        .await
        .map(|(output, _)| output)
}

/// Drain a pipe, storing at most `cap` bytes (unbounded when
/// `None`) while always consuming to EOF. Returns the stored
/// bytes plus whether anything was discarded past the cap.
async fn drain_capped(
    mut stream: impl tokio::io::AsyncRead + Unpin,
    cap: Option<usize>,
) -> (Vec<u8>, bool) {
    use tokio::io::AsyncReadExt;
    let mut stored: Vec<u8> = Vec::new();
    let mut truncated = false;
    let mut chunk = [0u8; 32 * 1024];
    loop {
        match stream.read(&mut chunk).await {
            Ok(0) => break,
            Ok(n) => {
                let piece = &chunk[..n];
                match cap {
                    None => stored.extend_from_slice(piece),
                    Some(cap) if stored.len() < cap => {
                        let room = cap - stored.len();
                        let take = room.min(piece.len());
                        stored.extend_from_slice(&piece[..take]);
                        if take < piece.len() {
                            truncated = true;
                        }
                    }
                    Some(_) => truncated = true,
                }
            }
            Err(_) => break,
        }
    }
    (stored, truncated)
}

async fn await_git_child_capped(
    mut child: tokio::process::Child,
    timeout: Duration,
    cancelled: Arc<AtomicBool>,
    stdout_cap: Option<usize>,
) -> Result<(std::process::Output, bool), Outcome> {
    let pid = child.id();

    let stdout_reader = child
        .stdout
        .take()
        .map(|s| tokio::spawn(drain_capped(s, stdout_cap)));
    let stderr_reader = child
        .stderr
        .take()
        .map(|s| tokio::spawn(drain_capped(s, Some(1024 * 1024))));

    let start = std::time::Instant::now();
    // Wait loop: poll cancellation + timeout + child exit at
    // a coarse interval. The poll granularity is small
    // enough that operator-visible latency stays below a
    // tick interval (the cron model is 2 min, so even 1s
    // granularity is fine), and large enough that the wait
    // syscall doesn't dominate runtime.
    let status: Result<std::process::ExitStatus, Outcome> = loop {
        if cancelled.load(Ordering::SeqCst) {
            kill_group(pid);
            let _ = child.wait().await;
            break Err(Outcome::Cancelled);
        }
        if start.elapsed() >= timeout {
            kill_group(pid);
            let _ = child.wait().await;
            break Err(Outcome::TimedOut);
        }
        match child.try_wait() {
            Ok(Some(_status)) => match child.wait().await {
                Ok(s) => break Ok(s),
                Err(err) => break Err(Outcome::Error(err)),
            },
            Ok(None) => tokio::time::sleep(Duration::from_millis(20)).await,
            Err(err) => {
                kill_group(pid);
                break Err(Outcome::Error(err));
            }
        }
    };

    // Collect whatever the readers captured. On the success path the
    // child exited (pipes EOF); on the timeout/cancel paths the kill
    // closed the write ends, so both tasks complete promptly.
    let (stdout, truncated) = match stdout_reader {
        Some(task) => task.await.unwrap_or_default(),
        None => (Vec::new(), false),
    };
    let (stderr, _) = match stderr_reader {
        Some(task) => task.await.unwrap_or_default(),
        None => (Vec::new(), false),
    };

    match status {
        Ok(status) => Ok((
            std::process::Output {
                status,
                stdout,
                stderr,
            },
            truncated,
        )),
        Err(kind) => Err(kind),
    }
}

/// How one git invocation obtains its credential:
/// the construction-time seeded PAT, a fresh per-invocation
/// provider-resolved token, or explicitly none (fail-closed
/// under App auth when no token resolved for the repo).
enum InvocationCredential<'a> {
    Seeded,
    #[cfg(unix)]
    Provided {
        token: &'a str,
        username: &'a str,
    },
    Denied,
}

/// Create the per-invocation daemon-private credential
/// directory under *root* (`<state_dir>/cred-tmp/<ulid>/`,
/// mode 0700 at both levels, #786) and return its path.
/// Mirrors `oci_env_file`'s daemon-private placement: the
/// token and helper files never land in the shared temp
/// dir, where other local users could observe or race
/// them. The ULID name is not derivable from run inputs;
/// collisions retry with a fresh ULID, bounded. `None` on
/// any creation failure (the caller then installs no
/// broker and git fails loudly under prompt suppression,
/// as before).
#[cfg(unix)]
fn create_cred_tmp_dir(root: &Path) -> Option<PathBuf> {
    use std::os::unix::fs::DirBuilderExt;
    const MAX_NAME_ATTEMPTS: usize = 16;
    let parent = root.join("cred-tmp");
    std::fs::DirBuilder::new()
        .mode(0o700)
        .recursive(true)
        .create(&parent)
        .ok()?;
    for _ in 0..MAX_NAME_ATTEMPTS {
        let dir = parent.join(ulid::Ulid::generate().to_string());
        match std::fs::DirBuilder::new().mode(0o700).create(&dir) {
            Ok(()) => return Some(dir),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(_) => return None,
        }
    }
    None
}

/// Reap stale per-invocation credential dirs under
/// `<root>/cred-tmp/` left by invocations whose process died
/// before `CredentialFiles::drop` could run (#834). Only
/// subdirectories whose name parses as a ULID (i.e. created by
/// `create_cred_tmp_dir`) and whose mtime is older than
/// `max_age` are removed; foreign entries — non-ULID names,
/// regular files, symlinks (file-type checks never follow) —
/// are untouched. A missing `cred-tmp` parent is a no-op.
/// Returns the number of dirs reaped (one log event when > 0).
#[cfg(unix)]
fn reap_stale_cred_tmp(root: &Path, max_age: Duration) -> usize {
    let parent = root.join("cred-tmp");
    let Ok(entries) = std::fs::read_dir(&parent) else {
        return 0;
    };
    let mut reaped = 0usize;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if ulid::Ulid::from_string(name).is_err() {
            continue;
        }
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if !file_type.is_dir() {
            continue;
        }
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        let Ok(modified) = metadata.modified() else {
            continue;
        };
        let Ok(age) = modified.elapsed() else {
            continue;
        };
        if age > max_age && std::fs::remove_dir_all(entry.path()).is_ok() {
            reaped += 1;
        }
    }
    if reaped > 0 {
        tracing::warn!(
            event = "cred_tmp_reaped",
            count = reaped,
            "reaped stale credential temp dirs from killed invocations"
        );
    }
    reaped
}

/// Test seam (house `*_for_tests` pattern): threshold-
/// parameterised entry to the stale-dir reaper so pins never
/// need mtime backdating.
#[cfg(unix)]
#[doc(hidden)]
pub fn reap_stale_cred_tmp_for_tests(root: &Path, max_age: Duration) -> usize {
    reap_stale_cred_tmp(root, max_age)
}

/// Write `token` (plus a newline) to a fresh 0600 file in
/// the per-invocation cred dir and return its path. The
/// credential helper reads the token from this file; the
/// caller deletes it once the git child exits. A file
/// rather than an inherited pipe fd: the helper runs
/// under `/bin/sh`, and dash closes inherited fds >= 10 at
/// startup, so fd-numbered delivery breaks on Debian/Ubuntu
/// whenever the parent-side pipe lands at fd >= 10 (the norm
/// in long-lived processes). A file is also replayable across
/// repeated credential fills, unlike a one-shot pipe.
#[cfg(unix)]
fn write_token_file(token: &str, dir: &Path) -> Option<PathBuf> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    use std::sync::atomic::AtomicU64;
    static TOKEN_COUNTER: AtomicU64 = AtomicU64::new(0);
    let path = dir.join(format!(
        "caduceus-credtoken-{}-{}",
        std::process::id(),
        TOKEN_COUNTER.fetch_add(1, Ordering::SeqCst)
    ));
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)
        .ok()?;
    file.write_all(token.as_bytes()).ok()?;
    file.write_all(b"\n").ok()?;
    Some(path)
}

/// Delete per-invocation credential files (token file + helper
/// script) once the git child has exited. Best-effort: a
/// leftover file in the daemon-private cred dir is inert,
/// but the token file should not linger.
fn cleanup_credential_files(paths: &[PathBuf]) {
    for path in paths {
        let _ = std::fs::remove_file(path);
    }
}

/// RAII guard for per-invocation credential files: deletes the
/// token file and helper script on drop, including when the
/// runner future is dropped mid-await (task abort), where an
/// explicit cleanup after the await would never run and the
/// token file would leak in the cred dir. The per-invocation
/// directory itself is removed after its files (#786).
struct CredentialFiles {
    files: Vec<PathBuf>,
    dir: Option<PathBuf>,
}

impl CredentialFiles {
    fn empty() -> Self {
        Self {
            files: Vec::new(),
            dir: None,
        }
    }
}

impl Drop for CredentialFiles {
    fn drop(&mut self) {
        cleanup_credential_files(&self.files);
        if let Some(dir) = &self.dir {
            let _ = std::fs::remove_dir(dir);
        }
    }
}

/// Write a credential helper script into the per-invocation
/// cred dir and return its path. The helper implements git's credential-helper
/// protocol (`get` → `username=`/`password=` lines on stdout),
/// reading the token from `token_path`. (The askpass shape —
/// echoing both lines for git to consume per prompt — feeds
/// each line back as a literal prompt answer; the helper
/// protocol is the one git parses.) Returns `None` on write
/// failure or an unusable username/path (the caller then
/// installs no broker and git fails loudly under prompt
/// suppression).
#[cfg(unix)]
fn write_credential_helper(token_path: &Path, username: &str, dir: &Path) -> Option<PathBuf> {
    use std::io::Write;
    use std::sync::atomic::AtomicU64;
    if username.is_empty()
        || !username
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
    {
        return None;
    }
    let token_path = token_path.to_str()?;
    if token_path.contains('\'') || token_path.contains('\n') {
        return None;
    }
    static HELPER_COUNTER: AtomicU64 = AtomicU64::new(0);
    let helper_path = dir.join(format!(
        "caduceus-credhelper-{}-{}",
        std::process::id(),
        HELPER_COUNTER.fetch_add(1, Ordering::SeqCst)
    ));
    let script = format!(
        "#!/bin/sh\n[ \"$1\" = get ] || exit 0\nread -r token < '{token_path}'\nprintf 'username={username}\\npassword=%s\\n' \"$token\"\n"
    );
    // create_new + restrictive mode (mirrors write_token_file):
    // a predictable temp path must never follow a pre-planted
    // symlink to an attacker-chosen target.
    use std::os::unix::fs::OpenOptionsExt;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o700)
        .open(&helper_path)
        .ok()?;
    file.write_all(script.as_bytes()).ok()?;
    drop(file);
    Some(helper_path)
}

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
fn build_command(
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
            match write_token_file(token, &dir) {
                Some(token_path) => {
                    match write_credential_helper(&token_path, credential_username, &dir) {
                        Some(helper_path) => {
                            command.arg("-c");
                            command.arg(format!("credential.helper={}", helper_path.display()));
                            credential_files.files.push(token_path);
                            credential_files.files.push(helper_path);
                            credential_files.dir = Some(dir);
                        }
                        None => {
                            let _ = std::fs::remove_file(&token_path);
                            let _ = std::fs::remove_dir(&dir);
                        }
                    }
                }
                None => {
                    let _ = std::fs::remove_dir(&dir);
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
fn kill_group(pid: Option<u32>) {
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
fn kill_group(_pid: Option<u32>) {
    // The daemon refuses to start on non-Unix; the runner
    // exists for completeness.
}

/// Truncate *bytes* to [`GIT_OUTPUT_BYTE_CAP`] and append a marker
/// so callers can tell the captured text was clipped. UTF-8 is
/// preserved by trimming at the last byte boundary inside the cap.
pub(crate) fn cap_text(bytes: &[u8]) -> String {
    if bytes.len() <= GIT_OUTPUT_BYTE_CAP {
        return String::from_utf8_lossy(bytes).into_owned();
    }
    let mut cut = GIT_OUTPUT_BYTE_CAP;
    while cut > 0 && !is_utf8_boundary(bytes, cut) {
        cut -= 1;
    }
    let mut text = String::from_utf8_lossy(&bytes[..cut]).into_owned();
    let dropped = bytes.len() - cut;
    text.push_str(&format!("\n...<truncated {dropped} bytes>"));
    text
}

/// Apply credential redaction then byte-cap. The redaction strips
/// `GITHUB_TOKEN=...`-shaped substrings so a token accidentally
/// printed by git can never reach a log line or a test failure
/// message.
pub(crate) fn redact_and_cap(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    cap_text(scrub(&text).as_bytes())
}

/// Test seam: expose the byte-cap so integration tests can assert the
/// truncation contract. Identical to the private [`cap_text`].
#[doc(hidden)]
pub fn cap_text_for_tests(bytes: &[u8]) -> String {
    cap_text(bytes)
}

/// Test seam: expose the redact-then-cap pipeline so integration
/// tests can assert the redaction contract. Identical to the private
/// [`redact_and_cap`].
#[doc(hidden)]
pub fn redact_and_cap_for_tests(bytes: &[u8]) -> String {
    redact_and_cap(bytes)
}

/// True when *bytes[..i]* is a valid UTF-8 prefix boundary.
fn is_utf8_boundary(bytes: &[u8], i: usize) -> bool {
    if i >= bytes.len() {
        return true;
    }
    let b = bytes[i];
    (b & 0xC0) != 0x80
}
