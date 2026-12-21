use std::ffi::OsStr;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use crate::github::client::client_core::app_provider_from_config;
use crate::github::AuthProvider;
use crate::infra::config::Config;
use crate::infra::error::{scrub, CaduceusError, CaduceusResult};
use crate::review::RepositoryId;

use super::command::build_command;
use super::credentials::InvocationCredential;
use super::drain::{await_git_child, cap_text, redact_and_cap, Outcome};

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
    pub(crate) inner: Arc<GitRunnerInner>,
}

pub(crate) struct GitRunnerInner {
    pub(crate) timeout: Duration,
    pub(crate) env_allowlist: Vec<String>,
    /// Seeded PAT for the credential helper. When set,
    /// `build_command` installs a helper script via
    /// `-c credential.helper=…` that reads the PAT from a
    /// per-invocation token file. `None` when no PAT is
    /// available (e.g. public repo or non-Unix fallback). The
    /// token lives in memory only (redacted in `Debug`); the
    /// on-disk file exists solely for the duration of one git
    /// invocation.
    #[cfg(unix)]
    pub(crate) seeded_token: Option<String>,
    /// Daemon-private root for per-invocation credential
    /// temp dirs (`<state_dir>/cred-tmp/<ulid>/`, 0700,
    /// #786): the token file and helper script live there
    /// for one invocation instead of the shared temp dir.
    #[cfg(unix)]
    pub(crate) state_dir: PathBuf,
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
    pub(crate) cancelled: Arc<AtomicBool>,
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
}
