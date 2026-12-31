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
#[cfg(unix)]
use super::credentials::reap_stale_cred_tmp;
use super::credentials::InvocationCredential;
use super::drain::{await_git_child, cap_text, redact_and_cap, Outcome};

/// Captured output truncates at this cap, with a
/// `...<truncated N bytes>` marker appended.
pub const GIT_OUTPUT_BYTE_CAP: usize = 32 * 1024;

/// Timeout fallback for a zero config (contract requires `> 0`).
const DEFAULT_GIT_TIMEOUT_SECONDS: u64 = 300;

/// Production staleness gate for the cred-tmp reaper:
/// twice the effective git timeout plus 60s. Takes the
/// already-resolved timeout (zero-config fallback applied by
/// the caller / test seam) so the gate can never diverge from
/// the timeout the runner enforces.
#[cfg(unix)]
fn cred_tmp_reap_max_age(effective_timeout_seconds: u64) -> Duration {
    Duration::from_secs(
        effective_timeout_seconds
            .saturating_mul(2)
            .saturating_add(60),
    )
}

/// Test seam: applies the zero-config fallback, then computes
/// the gate via `cred_tmp_reap_max_age`.
#[cfg(all(unix, feature = "test-seams"))]
#[doc(hidden)]
pub fn cred_tmp_reap_max_age_for_tests(cfg_timeout_seconds: u64) -> Duration {
    let timeout = if cfg_timeout_seconds == 0 {
        DEFAULT_GIT_TIMEOUT_SECONDS
    } else {
        cfg_timeout_seconds
    };
    cred_tmp_reap_max_age(timeout)
}

/// Canonical GitHub credential names (`src/worker/worker_contract.rs`):
/// injected, and scrubbed from the inherited environment so a
/// credential helper cannot surface them via `git credential fill`.
pub const DENIED_INHERITED_VARS: &[&str] = &[
    "GITHUB_TOKEN",
    "CADUCEUS_GITHUB_TOKEN",
    "GH_TOKEN",
    "CADUCEUS_GITHUB_APP_PRIVATE_KEY",
];

/// Variables preserved across `env_clear()`. Kept narrow (git needs
/// `PATH`/`HOME`); everything else is opt-in via *extras*.
pub const DEFAULT_INHERITED_ALLOWLIST: &[&str] =
    &["PATH", "HOME", "USER", "LANG", "LC_ALL", "TERM", "TMPDIR"];

/// Raw-byte outcome for NUL-delimited `-z` output (no lossy UTF-8
/// conversion, unlike [`GitOutput`]).
#[derive(Clone, Debug)]
pub struct GitOutputRaw {
    pub stdout: Vec<u8>,
    /// Stdout past the cap was drained and discarded (not stored),
    /// so the child never blocks on a full pipe.
    pub stdout_truncated: bool,
    /// Redacted, byte-capped stderr.
    pub stderr: String,
    /// `None` when killed by signal (e.g. SIGKILL on timeout).
    pub status: Option<i32>,
    /// Timeout ceiling hit; process group was SIGKILLed.
    pub timed_out: bool,
    pub cancelled: bool,
}

/// Git outcome; always returned (never panicked) so callers branch
/// on `timed_out`/`cancelled` instead of guessing from exit codes.
#[derive(Clone, Debug)]
pub struct GitOutput {
    /// Lossy UTF-8 stdout, byte-capped with truncation marker.
    pub stdout: String,
    /// Redacted, byte-capped stderr.
    pub stderr: String,
    /// `None` when killed by signal (e.g. SIGKILL on timeout).
    pub status: Option<i32>,
    /// Timeout ceiling hit; process group was SIGKILLed.
    pub timed_out: bool,
    pub cancelled: bool,
}

/// Shared runner built once per process; cheap to clone (`Arc`).
#[derive(Clone, Debug)]
pub struct GitRunner {
    pub(crate) inner: Arc<GitRunnerInner>,
}

pub(crate) struct GitRunnerInner {
    pub(crate) timeout: Duration,
    pub(crate) env_allowlist: Vec<String>,
    /// Seeded PAT for the credential helper: in memory only
    /// (redacted in `Debug`); its token file exists only for one
    /// invocation. `None` when no PAT is available.
    #[cfg(unix)]
    pub(crate) seeded_token: Option<String>,
    /// Daemon-private root for per-invocation credential temp
    /// dirs (0700, under `<state_dir>/cred-tmp/<ulid>/`), not shared tmp.
    #[cfg(unix)]
    pub(crate) state_dir: PathBuf,
    /// App provider for per-repo credentials (fresh token file per
    /// invocation). `None` keeps the seeded-PAT broker, unless
    /// `app_configured` (below) — then invocations fail closed
    /// with no credential rather than falling back to the PAT.
    app_provider: Option<Arc<dyn AuthProvider>>,
    /// A `github_app` block exists even if provider construction
    /// failed: repo-credential calls must deny, never use the PAT.
    app_configured: bool,
    /// Set by [`GitRunner::cancel`] so in-flight runs tear down on
    /// SIGINT/SIGTERM instead of waiting out the timeout.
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
    pub fn new(cfg: &Config) -> Self {
        Self::with_app_provider(cfg, app_provider_from_config(cfg))
    }

    pub fn with_client(cfg: &Config, client: &crate::github::Client) -> Self {
        Self::with_app_provider(cfg, client.app_provider())
    }

    fn with_app_provider(cfg: &Config, app_provider: Option<Arc<dyn AuthProvider>>) -> Self {
        Self::build(
            cfg,
            DEFAULT_INHERITED_ALLOWLIST
                .iter()
                .map(|s| s.to_string())
                .collect(),
            app_provider,
        )
    }

    /// Runner preserving defaults plus *extras* (test seam for
    /// otherwise-stripped names).
    pub fn with_allowlist(cfg: &Config, extras: Vec<String>) -> Self {
        Self::build(cfg, extras, app_provider_from_config(cfg))
    }

    fn build(
        cfg: &Config,
        extras: Vec<String>,
        app_provider: Option<Arc<dyn AuthProvider>>,
    ) -> Self {
        let timeout_seconds = if cfg.git_timeout_seconds == 0 {
            DEFAULT_GIT_TIMEOUT_SECONDS
        } else {
            cfg.git_timeout_seconds
        };
        #[cfg(unix)]
        let seeded_token = cfg.github_token.clone();
        let app_configured = cfg.github_app.is_some();
        // Reap credential temp dirs orphaned by a killed
        // predecessor: Drop cannot run under SIGKILL, so
        // a mid-invocation kill leaves a live token file at rest.
        // Age-gated (2× this runner's git timeout + 60s): a live
        // invocation's broker dir is at most one git timeout old,
        // so construction can never reap a dir still in use by a
        // runner sharing this state_dir whose timeout is ≤ this
        // runner's. Daemon runners share one Config timeout;
        // helper runners use the /tmp shim state_dir, whose
        // cred-tmp dirs are only created by shim-timeout
        // runners. Best-effort: never fails construction.
        #[cfg(unix)]
        {
            reap_stale_cred_tmp(&cfg.state_dir, cred_tmp_reap_max_age(timeout_seconds));
        }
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

    /// Idempotent and thread-safe.
    pub fn cancel(&self) {
        self.inner.cancelled.store(true, Ordering::SeqCst);
    }

    pub fn is_cancelled(&self) -> bool {
        self.inner.cancelled.load(Ordering::SeqCst)
    }

    /// Run `git`; *operation* labels timeout/error variants so
    /// failures are attributable in the structured log.
    pub async fn run(&self, operation: &'static str, args: &[&OsStr]) -> CaduceusResult<GitOutput> {
        self.run_in(
            &Config::test_defaults(Path::new("/tmp")),
            operation,
            args,
            None,
        )
        .await
    }

    /// Run `git` in *cwd* when set (tests pin the working
    /// directory here).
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

    /// Run with the App credential for `repo`. With no provider
    /// this is [`GitRunner::run`]; with one, an unresolved repo
    /// token runs credential-less — never the seeded PAT
    /// (fail-closed across auth modes).
    pub async fn run_with_repo_credential(
        &self,
        operation: &'static str,
        args: &[&OsStr],
        repo: &RepositoryId,
    ) -> CaduceusResult<GitOutput> {
        let Some(provider) = &self.inner.app_provider else {
            // No provider: seeded broker, unless App auth is
            // configured-but-broken, which fails closed (no PAT
            // fallback).
            let credential = if self.inner.app_configured {
                InvocationCredential::Denied
            } else {
                InvocationCredential::Seeded
            };
            return self.run_in_inner(operation, args, None, credential).await;
        };
        let token = provider.bearer_for_repo(repo).await?;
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
