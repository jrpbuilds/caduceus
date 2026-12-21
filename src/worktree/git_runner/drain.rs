use std::ffi::{OsStr, OsString};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use crate::infra::config::Config;
use crate::infra::error::{scrub, CaduceusError, CaduceusResult};
use crate::review::RepositoryId;

use super::command::{build_command, kill_group};
use super::run::{GitOutput, GitOutputRaw, GitRunner, GIT_OUTPUT_BYTE_CAP};

impl GitRunner {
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
}

pub(crate) enum Outcome {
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
pub(crate) async fn await_git_child(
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

pub(crate) async fn await_git_child_capped(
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
