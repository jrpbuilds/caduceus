//! Crash-safe OCI lifecycle and startup reconciliation.
//!
//! This module intentionally has one orchestration core.  The executor and
//! reconciliation code only prepare an [`OciAdapter`] and call that core;
//! argv construction, teardown bounds, removal confirmation, and heartbeat
//! ownership therefore cannot drift between the two paths.

use std::fs::{self, File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use fs2::FileExt;
use tokio::io::AsyncReadExt as _;
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

use crate::executor::oci_env_file::OciEnvFile;
use crate::executor::run_artifacts::{
    is_transcript_truncation, BoundedTranscriptWriter, WorkerRunPaths,
};
use crate::executor::sandbox_renderer::{
    OCI_DAEMON_ID_DISCOVERY_TEMPLATE, OCI_DAEMON_LABEL, OCI_RUN_ID_DISCOVERY_TEMPLATE,
    OCI_RUN_ID_PS_TEMPLATE,
};
use crate::executor::sandbox_spec::{SandboxEngine, SandboxSpec};
use crate::executor::SupervisorOutcome;
use crate::infra::config::Config;
use crate::infra::error::{CaduceusError, CaduceusResult};
use crate::state::oci_run::{ContainerRunRow, OciLifecycleState, OciRunState};
use crate::worker::heartbeat::{
    clear_heartbeat, write_heartbeat_record, Heartbeat, HEARTBEAT_FILE_VERSION,
};

/// Maximum time spent on one engine command during teardown.
pub const OCI_DIAGNOSTIC_MAX_BYTES: u64 = 1024 * 1024;

/// Bounded tail (bytes) of the drained engine log retained in
/// memory purely to name the failure cause in the abnormal-exit
/// warning. The full bounded capture still lands in
/// `engine.log` on disk; this tail is the log-line-sized excerpt.
pub const OCI_DIAGNOSTIC_TAIL_BYTES: usize = 4096;

/// Filename of the per-run OCI lifecycle lock under
/// `<state_dir>/oci-runs/<run_id>/`.
pub const OCI_LIFECYCLE_LOCK_FILENAME: &str = "lifecycle.lock";

/// Nonblocking exclusive `flock` on
/// `<state_dir>/oci-runs/<run_id>/lifecycle.lock`. Held across container
/// lifecycle execution so peer startup reconciliation never tears down a
/// live container or unresolved DB row.
#[derive(Debug)]
pub struct RunLifecycleLock {
    file: File,
}

impl RunLifecycleLock {
    /// Attempt to take the exclusive per-run lifecycle lock. Returns
    /// `Ok(None)` when another process already holds it.
    pub fn try_acquire(state_dir: &Path, run_id: &str) -> CaduceusResult<Option<Self>> {
        let run_dir = state_dir.join("oci-runs").join(run_id);
        fs::create_dir_all(&run_dir)?;
        let lock_path = run_dir.join(OCI_LIFECYCLE_LOCK_FILENAME);
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)?;
        match file.try_lock_exclusive() {
            Ok(()) => Ok(Some(Self { file })),
            Err(err)
                if err.kind() == std::io::ErrorKind::WouldBlock
                    || err.kind() == std::io::ErrorKind::AlreadyExists =>
            {
                Ok(None)
            }
            Err(err) => Err(err.into()),
        }
    }
}

impl Drop for RunLifecycleLock {
    fn drop(&mut self) {
        if let Err(err) = self.file.unlock() {
            tracing::debug!(error = %err, "OCI lifecycle lock unlock failed; OS will reap");
        }
    }
}

/// Timeout values used by the single lifecycle path.
#[derive(Clone, Debug)]
pub struct LifecycleTimeouts {
    pub worker_timeout: Duration,
    pub stop_grace: Duration,
    pub kill_timeout: Duration,
}

impl LifecycleTimeouts {
    pub fn from_config(cfg: &Config) -> Self {
        Self {
            worker_timeout: Duration::from_secs(cfg.run_timeout_seconds),
            stop_grace: Duration::from_secs(cfg.sandbox().stop_timeout_seconds),
            kill_timeout: Duration::from_secs(cfg.sandbox().kill_timeout_seconds),
        }
    }
}

/// The only adapter used by lifecycle and reconciliation.  It owns the
/// engine binary, all lifecycle argv builders, the durable state handle, and
/// the one create argv rendered by the sandbox adapter.
pub struct OciAdapter {
    engine: SandboxEngine,
    binary: PathBuf,
    state: Option<Arc<dyn OciRunState>>,
    state_dir: PathBuf,
    daemon_id: String,
    issue_id: String,
    worker_command_sha256: String,
    create_argv: Vec<String>,
    env_file: Mutex<Option<OciEnvFile>>,
}

impl std::fmt::Debug for OciAdapter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OciAdapter")
            .field("engine", &self.engine)
            .field("binary", &self.binary)
            .field("state_dir", &self.state_dir)
            .field("daemon_id", &self.daemon_id)
            .field("issue_id", &self.issue_id)
            .finish()
    }
}

impl OciAdapter {
    /// Construct the adapter for a real executor run.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        engine: SandboxEngine,
        state: Arc<dyn OciRunState>,
        state_dir: PathBuf,
        daemon_id: String,
        issue_id: String,
        worker_command_sha256: String,
        create_argv: Vec<String>,
        env_file: Option<OciEnvFile>,
    ) -> Self {
        let binary = create_argv
            .first()
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(engine.binary_name()));
        Self {
            engine,
            binary,
            state: Some(state),
            state_dir,
            daemon_id,
            issue_id,
            worker_command_sha256,
            create_argv,
            env_file: Mutex::new(env_file),
        }
    }

    fn for_reconciliation(cfg: &Config, state: Arc<dyn OciRunState>, daemon_id: &str) -> Self {
        Self {
            engine: cfg.sandbox().engine,
            binary: PathBuf::from(cfg.sandbox().engine.binary_name()),
            state: Some(state),
            state_dir: cfg.state_dir.clone(),
            daemon_id: daemon_id.to_string(),
            issue_id: String::new(),
            worker_command_sha256: String::new(),
            create_argv: Vec::new(),
            env_file: Mutex::new(None),
        }
    }

    fn for_discovery(cfg: &Config, daemon_id: &str) -> Self {
        Self {
            engine: cfg.sandbox().engine,
            binary: PathBuf::from(cfg.sandbox().engine.binary_name()),
            state: None,
            state_dir: cfg.state_dir.clone(),
            daemon_id: daemon_id.to_string(),
            issue_id: String::new(),
            worker_command_sha256: String::new(),
            create_argv: Vec::new(),
            env_file: Mutex::new(None),
        }
    }

    pub fn engine(&self) -> SandboxEngine {
        self.engine
    }

    pub fn state(&self) -> Option<&Arc<dyn OciRunState>> {
        self.state.as_ref()
    }

    pub fn argv_create(&self) -> Vec<String> {
        self.create_argv.clone()
    }

    pub fn argv_start(&self, container_id: &str) -> Vec<String> {
        vec![
            self.binary.display().to_string(),
            "start".to_string(),
            container_id.to_string(),
        ]
    }

    pub fn argv_wait(&self, container_id: &str) -> Vec<String> {
        vec![
            self.binary.display().to_string(),
            "wait".to_string(),
            container_id.to_string(),
        ]
    }

    pub fn argv_stop(&self, grace: Duration, container_id: &str) -> Vec<String> {
        vec![
            self.binary.display().to_string(),
            "stop".to_string(),
            "--time".to_string(),
            grace.as_secs().to_string(),
            container_id.to_string(),
        ]
    }

    pub fn argv_kill(&self, container_id: &str) -> Vec<String> {
        vec![
            self.binary.display().to_string(),
            "kill".to_string(),
            container_id.to_string(),
        ]
    }

    pub fn argv_rm_force(&self, container_id: &str) -> Vec<String> {
        vec![
            self.binary.display().to_string(),
            "rm".to_string(),
            "--force".to_string(),
            container_id.to_string(),
        ]
    }

    pub fn argv_inspect(&self, container_id: &str) -> Vec<String> {
        vec![
            self.binary.display().to_string(),
            "inspect".to_string(),
            "--format".to_string(),
            OCI_RUN_ID_DISCOVERY_TEMPLATE.to_string(),
            container_id.to_string(),
        ]
    }

    fn take_env_file(&self) {
        let _ = self.env_file.lock().expect("OCI env-file mutex").take();
    }
}

/// Run one OCI container through the sole crash-safe lifecycle.
pub async fn run_oci_lifecycle(
    spec: &SandboxSpec,
    adapter: &OciAdapter,
    cfg: &LifecycleTimeouts,
    cancel: CancellationToken,
    pressure: CancellationToken,
) -> CaduceusResult<SupervisorOutcome> {
    let state = adapter
        .state
        .as_ref()
        .ok_or_else(|| CaduceusError::Other("OCI lifecycle adapter has no state".to_string()))?;
    let input = RunInput {
        run_id: spec.name().to_string(),
        issue_id: adapter.issue_id.clone(),
        target: adapter.issue_id.clone(),
        worker_command_sha256: adapter.worker_command_sha256.clone(),
    };
    run_lifecycle_core(&input, state.as_ref(), adapter, cfg, cancel, pressure).await
}

struct RunInput {
    run_id: String,
    issue_id: String,
    /// [`crate::executor::WorkTarget::display()`] — the heartbeat
    /// identity for this run (issue `owner/repo#N`, PR
    /// `owner/repo#pr/N`).
    target: String,
    worker_command_sha256: String,
}

async fn run_lifecycle_core(
    input: &RunInput,
    state: &dyn OciRunState,
    adapter: &OciAdapter,
    cfg: &LifecycleTimeouts,
    cancel: CancellationToken,
    pressure: CancellationToken,
) -> CaduceusResult<SupervisorOutcome> {
    let _lifecycle_lock = RunLifecycleLock::try_acquire(&adapter.state_dir, &input.run_id)?
        .ok_or_else(|| {
            CaduceusError::Other(format!(
                "OCI lifecycle lock contended for run_id {}",
                input.run_id
            ))
        })?;
    let now = chrono::Utc::now().to_rfc3339();
    state.insert(&ContainerRunRow {
        run_id: input.run_id.clone(),
        container_id: None,
        state: OciLifecycleState::Created,
        engine: format!("{:?}", adapter.engine),
        created_at: now.clone(),
        updated_at: now,
        daemon_id: adapter.daemon_id.clone(),
        issue_id: input.issue_id.clone(),
        worker_command_sha256: input.worker_command_sha256.clone(),
    })?;

    if cancel.is_cancelled() || pressure.is_cancelled() {
        return Err(CaduceusError::Cancelled);
    }
    let created = bounded_command(&adapter.argv_create(), cfg.kill_timeout, "create").await;
    // The env file contains the complete worker environment and must disappear
    // immediately after create, regardless of create's result.
    adapter.take_env_file();
    let container_id = created?;
    state.update_container_id(&input.run_id, &container_id)?;

    let start = adapter.argv_start(&container_id);
    if let Err(err) = bounded_command(&start, cfg.kill_timeout, "start").await {
        let _ = teardown_container(input, state, adapter, &container_id, cfg, false).await;
        return Err(err);
    }
    state.update_state(&input.run_id, &OciLifecycleState::Running)?;

    let paths = WorkerRunPaths::new(adapter.state_dir.clone(), input.run_id.clone());
    paths.ensure_dirs()?;
    let started_at = chrono::Utc::now();
    write_heartbeat_record(
        &Heartbeat {
            version: HEARTBEAT_FILE_VERSION,
            run_id: input.run_id.clone(),
            pid: std::process::id(),
            started_at,
            updated_at: started_at,
            target: input.target.clone(),
            transcript_path: paths.transcript_path.clone(),
        },
        &paths.heartbeat_path,
    )?;
    let heartbeat_cancel = CancellationToken::new();
    let heartbeat_task =
        spawn_heartbeat(paths.clone(), input, started_at, heartbeat_cancel.clone());

    let wait_argv = adapter.argv_wait(&container_id);
    enum Race {
        Exit(i32),
        Pressure,
        Cancelled,
        TimedOut,
        Failed(CaduceusError),
    }
    let race = tokio::select! {
        biased;
        output = command_output(&wait_argv, "wait") => {
            match output {
                Ok(value) => Race::Exit(parse_exit_code(&value)),
                Err(err) => Race::Failed(err),
            }
        }
        _ = pressure.cancelled() => Race::Pressure,
        _ = cancel.cancelled() => Race::Cancelled,
        _ = tokio::time::sleep(cfg.worker_timeout) => Race::TimedOut,
    };
    heartbeat_cancel.cancel();
    let _ = heartbeat_task.await;
    let _ = clear_heartbeat(&paths.heartbeat_path);

    let (outcome, exited) = match race {
        Race::Exit(code) => {
            // A state-write failure must not skip both
            // diagnostic capture and teardown below (the container
            // would be left for reconciliation with no diagnosis).
            // Best-effort: warn and fall through; the row stays
            // Running for startup reconciliation to resolve.
            if let Err(err) = state.update_state(&input.run_id, &OciLifecycleState::Exited(code)) {
                tracing::warn!(
                    run_id = %input.run_id,
                    error = %err,
                    "oci_runs Exited update failed; continuing to diagnostic capture and teardown"
                );
            }
            (
                SupervisorOutcome {
                    status: code,
                    signaled: false,
                    timed_out: false,
                    cancelled: false,
                    disk_pressure: false,
                },
                true,
            )
        }
        Race::Pressure => (
            SupervisorOutcome {
                status: 125,
                signaled: true,
                timed_out: false,
                cancelled: false,
                disk_pressure: true,
            },
            false,
        ),
        Race::Cancelled => (
            SupervisorOutcome {
                status: 130,
                signaled: true,
                timed_out: false,
                cancelled: true,
                disk_pressure: false,
            },
            false,
        ),
        Race::TimedOut => (
            SupervisorOutcome {
                status: 124,
                signaled: true,
                timed_out: true,
                cancelled: false,
                disk_pressure: false,
            },
            false,
        ),
        Race::Failed(err) => {
            // Name the cause before teardown removes the
            // container — the wait error plus the bounded engine-log
            // tail, with the retained log path for full detail.
            let run_dir = adapter.state_dir.join("oci-runs").join(&input.run_id);
            let diagnostic_tail = capture_engine_logs(
                adapter,
                &container_id,
                &input.run_id,
                &run_dir,
                cfg.kill_timeout,
            )
            .await;
            let tail_for_log = diagnostic_tail.as_deref().map(diagnostic_tail_for_log);
            tracing::warn!(
                run_id = %input.run_id,
                error = %err,
                engine_log = %run_dir.join("engine.log").display(),
                diagnostic_tail = tail_for_log.as_deref().unwrap_or(""),
                "OCI wait failed; retaining engine log for diagnosis"
            );
            let removed =
                teardown_container(input, state, adapter, &container_id, cfg, false).await;
            if !removed {
                tracing::warn!(run_id = %input.run_id, "OCI wait failed and removal is pending reconciliation");
            }
            return Err(err);
        }
    };

    // Capture diagnostics while the container still exists, before rm.
    // This is best effort and cannot change the supervisor outcome.
    // Bounded by `kill_timeout` (one engine command, like the
    // teardown steps) so the post-race path — and therefore the
    // `LeaseGuard` lifetime the lease GC's teardown allowance
    // assumes — stays bounded even if the engine `logs` call
    // hangs.
    let run_dir = adapter.state_dir.join("oci-runs").join(&input.run_id);
    let diagnostic_tail = capture_engine_logs(
        adapter,
        &container_id,
        &input.run_id,
        &run_dir,
        cfg.kill_timeout,
    )
    .await;
    let tail_for_log = diagnostic_tail.as_deref().map(diagnostic_tail_for_log);

    // An abnormal container exit previously vanished — the
    // exit status was dropped here and the failure surfaced later
    // as a bare missing-result error with no cause. Name it now:
    // status/flags + bounded engine-log tail, with the retained
    // per-run engine.log as the durable artefact. A cancelled run
    // is operator-intended rather than a failure: it logs at info
    // and drops an empty engine.log, keeping only a non-empty
    // pre-cancel capture. Logs-first by design: `oci_runs` rows
    // stay lifecycle-only (crash-recovery state, retention-swept);
    // a persisted error column is a separate schema slice.
    let engine_log = run_dir.join("engine.log");
    if outcome.cancelled {
        let removed_empty = std::fs::symlink_metadata(&engine_log)
            .is_ok_and(|meta| meta.is_file() && meta.len() == 0)
            && std::fs::remove_file(&engine_log).is_ok();
        let engine_log_retained = !removed_empty
            && std::fs::symlink_metadata(&engine_log).is_ok_and(|meta| meta.is_file());
        tracing::info!(
            run_id = %input.run_id,
            status = outcome.status,
            signaled = outcome.signaled,
            cancelled = outcome.cancelled,
            engine_log_retained,
            "OCI run cancelled"
        );
    } else if outcome.status != 0 || outcome.signaled {
        tracing::warn!(
            run_id = %input.run_id,
            status = outcome.status,
            signaled = outcome.signaled,
            timed_out = outcome.timed_out,
            cancelled = outcome.cancelled,
            disk_pressure = outcome.disk_pressure,
            engine_log = %engine_log.display(),
            diagnostic_tail = tail_for_log.as_deref().unwrap_or(""),
            "OCI run ended abnormally; retaining engine log for diagnosis"
        );
    }

    let _ = teardown_container(input, state, adapter, &container_id, cfg, exited).await;
    Ok(outcome)
}

/// Drain `<engine> logs <container>` into the bounded per-run
/// `engine.log` and return the bounded tail of what was drained
/// so an abnormal exit can name its cause in the log
/// line. The tail is returned even when the disk capture
/// truncates at the cap or the drain times out (partial tail):
/// those are exactly the verbose-crash cases where the last
/// bytes matter most, while `engine.log` keeps the first cap
/// worth of output. Returns `None` only when nothing was drained.
async fn capture_engine_logs(
    adapter: &OciAdapter,
    container_id: &str,
    run_id: &str,
    run_dir: &std::path::Path,
    capture_timeout: Duration,
) -> Option<String> {
    let path = run_dir.join("engine.log");
    let parent = path.parent()?;
    let _ = std::fs::create_dir_all(parent);
    let mut writer = match BoundedTranscriptWriter::new(path.clone(), OCI_DIAGNOSTIC_MAX_BYTES) {
        Ok(writer) => writer,
        Err(err) => {
            tracing::warn!(
                run_id = run_id,
                engine_log = %path.display(),
                error = %err,
                "OCI diagnostic capture setup failed"
            );
            return None;
        }
    };
    let mut logs_cmd = Command::new(&adapter.binary);
    crate::executor::oci_engine::apply_scrubbed_engine_env(&mut logs_cmd);
    let mut child = match logs_cmd
        .args(["logs", container_id])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
    {
        Ok(child) => child,
        Err(err) => {
            tracing::warn!(
                run_id = run_id,
                engine_log = %path.display(),
                error = %err,
                "OCI diagnostic capture spawn failed"
            );
            return None;
        }
    };
    let mut stdout = child.stdout.take().expect("stdout is piped");
    let mut stderr = child.stderr.take().expect("stderr is piped");
    let mut out = vec![0_u8; 8 * 1024];
    let mut err_buf = vec![0_u8; 8 * 1024];
    let mut tail: Vec<u8> = Vec::new();
    let deadline = tokio::time::sleep(capture_timeout);
    tokio::pin!(deadline);
    let mut timed_out = false;
    let (mut stdout_open, mut stderr_open) = (true, true);
    while stdout_open || stderr_open {
        tokio::select! {
            biased;
            _ = &mut deadline => {
                timed_out = true;
                break;
            }
            read = stdout.read(&mut out), if stdout_open => match read {
                Ok(0) | Err(_) => stdout_open = false,
                Ok(n) => {
                    writer.write_bytes(&out[..n]);
                    tail.extend_from_slice(&out[..n]);
                    let excess = tail.len().saturating_sub(OCI_DIAGNOSTIC_TAIL_BYTES);
                    if excess > 0 {
                        tail.drain(..excess);
                    }
                }
            },
            read = stderr.read(&mut err_buf), if stderr_open => match read {
                Ok(0) | Err(_) => stderr_open = false,
                Ok(n) => {
                    writer.write_bytes(&err_buf[..n]);
                    tail.extend_from_slice(&err_buf[..n]);
                    let excess = tail.len().saturating_sub(OCI_DIAGNOSTIC_TAIL_BYTES);
                    if excess > 0 {
                        tail.drain(..excess);
                    }
                }
            },
        }
    }
    if !timed_out
        && tokio::time::timeout_at(deadline.deadline(), child.wait())
            .await
            .is_err()
    {
        // EOF reached but the `logs` child itself has not exited
        // (it closed its stdio and hangs): the capture deadline
        // still bounds the wait so teardown is never blocked —
        // fall into the same timeout finalize path below.
        timed_out = true;
    }
    if timed_out {
        // Dropping `child` (`kill_on_drop`) stops the drain; bytes
        // already flushed stay as the partial diagnostic log, and
        // the in-memory tail still names what was read.
        drop(child);
        let _ =
            crate::executor::run_artifacts::truncate_transcript(&path, OCI_DIAGNOSTIC_MAX_BYTES);
        let _ = writer.finalize();
        tracing::warn!(
            run_id = run_id,
            engine_log = %path.display(),
            timeout_secs = capture_timeout.as_secs(),
            "OCI diagnostic capture timed out; keeping partial log"
        );
    } else {
        let _ =
            crate::executor::run_artifacts::truncate_transcript(&path, OCI_DIAGNOSTIC_MAX_BYTES);
        match writer.finalize() {
            Ok(()) => {}
            Err(err) if is_transcript_truncation(&err) => {
                tracing::info!(
                    run_id = run_id,
                    engine_log = %path.display(),
                    error = %err,
                    "OCI diagnostic capture truncated at cap; keeping bounded log"
                );
            }
            Err(err) => {
                tracing::warn!(
                    run_id = run_id,
                    engine_log = %path.display(),
                    error = %err,
                    "OCI diagnostic capture finalize failed; keeping drained tail"
                );
            }
        }
    }
    let tail_text = String::from_utf8_lossy(&tail).trim().to_string();
    if tail_text.is_empty() {
        None
    } else {
        Some(tail_text)
    }
}

/// Scrub a diagnostic tail before it crosses from the 0o600
/// per-run `engine.log` into wider-retention daemon logs
/// The same boundary provider error excerpts pass
/// (`scrub` + registered secret values), plus control-character
/// neutralization so the field stays single-line even under a
/// non-JSON formatter. The on-disk capture is unchanged.
fn diagnostic_tail_for_log(tail: &str) -> String {
    let scrubbed = crate::infra::error::redact_registered_values(&crate::infra::error::scrub(tail));
    scrubbed
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

fn spawn_heartbeat(
    paths: WorkerRunPaths,
    input: &RunInput,
    started_at: chrono::DateTime<chrono::Utc>,
    cancellation: CancellationToken,
) -> tokio::task::JoinHandle<()> {
    let run_id = input.run_id.clone();
    let target = input.target.clone();
    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = cancellation.cancelled() => break,
                _ = tokio::time::sleep(Duration::from_secs(5)) => {
                    let now = chrono::Utc::now();
                    let record = Heartbeat {
                        version: HEARTBEAT_FILE_VERSION,
                        run_id: run_id.clone(),
                        pid: std::process::id(),
                        started_at,
                        updated_at: now,
                        target: target.clone(),
                        transcript_path: paths.transcript_path.clone(),
                    };
                    if write_heartbeat_record(&record, &paths.heartbeat_path).is_err() {
                        break;
                    }
                }
            }
        }
    })
}

/// Shared bounded stop → kill → rm → inspect teardown.  The local token is
/// intentionally fresh and is never a child of the parent run token.
async fn teardown_container(
    input: &RunInput,
    state: &dyn OciRunState,
    adapter: &OciAdapter,
    container_id: &str,
    cfg: &LifecycleTimeouts,
    already_exited: bool,
) -> bool {
    let _fresh_lifecycle_token = CancellationToken::new();
    let stop = bounded_command(
        &adapter.argv_stop(cfg.stop_grace, container_id),
        cfg.stop_grace,
        "stop",
    )
    .await;
    if stop.is_ok() {
        let _ = state.update_state(&input.run_id, &OciLifecycleState::Stopped);
    } else if !already_exited
        && bounded_command(&adapter.argv_kill(container_id), cfg.kill_timeout, "kill")
            .await
            .is_ok()
    {
        let _ = state.update_state(&input.run_id, &OciLifecycleState::Killed);
    }

    let _ = bounded_command(&adapter.argv_rm_force(container_id), cfg.kill_timeout, "rm").await;
    let absent = confirm_absent(adapter, container_id, cfg.kill_timeout).await;
    let _ = state.update_state(
        &input.run_id,
        if absent {
            &OciLifecycleState::Removed
        } else {
            &OciLifecycleState::PendingReconciliation
        },
    );
    absent
}

async fn confirm_absent(adapter: &OciAdapter, container_id: &str, timeout: Duration) -> bool {
    match bounded_command_with_status(&adapter.argv_inspect(container_id), timeout, "inspect").await
    {
        Ok(_) => false,
        Err((_, stderr)) => {
            let lower = stderr.to_ascii_lowercase();
            lower.contains("no such")
                || lower.contains("not found")
                || lower.contains("does not exist")
        }
    }
}

async fn bounded_command(
    argv: &[String],
    limit: Duration,
    step: &'static str,
) -> CaduceusResult<String> {
    match bounded_command_with_status(argv, limit, step).await {
        Ok(stdout) => Ok(stdout),
        Err((error, _stderr)) => Err(error),
    }
}

/// Wait is deliberately not wrapped in a second timeout: its timeout is the
/// explicit timer arm in the biased race above. Dropping the future on a
/// cancellation/pressure win still leaves teardown responsible for stopping
/// the engine container.
async fn command_output(argv: &[String], step: &'static str) -> CaduceusResult<String> {
    let mut command = Command::new(&argv[0]);
    crate::executor::oci_engine::apply_scrubbed_engine_env(&mut command);
    command.args(&argv[1..]).kill_on_drop(true);
    match command.output().await {
        Ok(output) if output.status.success() => {
            Ok(String::from_utf8_lossy(&output.stdout).to_string())
        }
        Ok(output) => Err(to_oci_error(step, &String::from_utf8_lossy(&output.stderr))),
        Err(err) => Err(to_oci_error(step, &err.to_string())),
    }
}

async fn bounded_command_with_status(
    argv: &[String],
    limit: Duration,
    step: &'static str,
) -> Result<String, (CaduceusError, String)> {
    if argv.is_empty() {
        return Err((
            to_oci_error(step, "empty OCI argv"),
            "empty OCI argv".to_string(),
        ));
    }
    let mut command = Command::new(&argv[0]);
    crate::executor::oci_engine::apply_scrubbed_engine_env(&mut command);
    command.args(&argv[1..]).kill_on_drop(true);
    let result = tokio::time::timeout(limit, command.output()).await;
    let output = match result {
        Ok(Ok(output)) => output,
        Ok(Err(err)) => {
            let detail = err.to_string();
            return Err((to_oci_error(step, &detail), detail));
        }
        Err(_) => {
            let detail = format!("{step} command timed out");
            return Err((to_oci_error(step, &detail), detail));
        }
    };
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
    if output.status.success() {
        Ok(stdout.trim().to_string())
    } else {
        Err((to_oci_error(step, &stderr), stderr))
    }
}

fn to_oci_error(step: &'static str, detail: &str) -> CaduceusError {
    match step {
        "create" => CaduceusError::OciCreateFailed {
            context: step,
            stderr: detail.to_string(),
        },
        "start" => CaduceusError::OciStartFailed {
            context: step,
            stderr: detail.to_string(),
        },
        "wait" => CaduceusError::OciWaitFailed {
            context: step,
            stderr: detail.to_string(),
        },
        "stop" => CaduceusError::OciStopFailed {
            context: step,
            stderr: detail.to_string(),
        },
        "rm" => CaduceusError::OciRemoveFailed {
            context: step,
            stderr: detail.to_string(),
        },
        _ => CaduceusError::OciEngineUnavailable {
            detail: detail.to_string(),
        },
    }
}

/// Reconcile this installation's containers and unresolved rows at startup.
/// Whether an engine binary resolves the way spawn would resolve
/// it: paths with a directory component are checked directly,
/// bare names are searched on PATH.
fn engine_binary_resolvable(binary: &Path) -> bool {
    if binary.parent().is_some_and(|p| !p.as_os_str().is_empty()) {
        return binary.exists();
    }
    let Some(path_var) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&path_var).any(|dir| dir.join(binary).exists())
}

pub async fn reconcile_installation(
    cfg: &Config,
    state: Arc<dyn OciRunState>,
    daemon_id: &str,
    cancellation: CancellationToken,
) -> CaduceusResult<()> {
    // A no-sandbox config (in-process engine under the
    // default oci executor) loads legitimately; reconciliation
    // has no engine config and no containers could exist under
    // it. Skip instead of panicking in `cfg.sandbox()`.
    if cfg.sandbox.is_none() {
        tracing::warn!(
            event = "oci_reconcile_skipped_no_sandbox",
            "no sandbox section configured; skipping OCI reconciliation"
        );
        return Ok(());
    }
    let adapter = OciAdapter::for_reconciliation(cfg, Arc::clone(&state), daemon_id);
    // No engine binary, no containers could be listed or managed:
    // skip startup recovery (rows stay for a later tick once an
    // engine exists) instead of failing the tick before any work
    // runs. Dispatch surfaces a missing engine per-run and doctor
    // readiness reports it up front; a present-but-unreachable
    // engine still fails loudly at the list step below.
    if !engine_binary_resolvable(&adapter.binary) {
        tracing::warn!(
            event = "oci_reconcile_skipped_no_engine_binary",
            binary = %adapter.binary.display(),
            "engine binary not found; skipping startup OCI reconciliation"
        );
        return Ok(());
    }
    let rows = state.list_by_daemon_id(daemon_id)?;
    let containers = list_labeled_containers(&adapter, daemon_id).await?;
    let mut seen_runs = std::collections::HashSet::new();

    for (container_id, run_id) in containers {
        if cancellation.is_cancelled() {
            break;
        }
        seen_runs.insert(run_id.clone());
        let _lifecycle_lock = match RunLifecycleLock::try_acquire(&adapter.state_dir, &run_id)? {
            Some(lock) => lock,
            None => {
                tracing::info!(
                    event = "oci_reconcile_skipped_active_lock",
                    run_id = %run_id,
                    container_id = %container_id,
                    "startup reconciliation skipping active container owned by peer process"
                );
                continue;
            }
        };
        let row = rows.iter().find(|row| row.run_id == run_id).cloned();
        match row {
            Some(row) if !row.state.is_terminal() => {
                tracing::warn!(
                    event = "oci_reconcile_teardown",
                    run_id = %row.run_id,
                    container_id = %container_id,
                    row_state = %row.state,
                    reason = "nonterminal_row",
                    "startup reconciliation tearing down labeled container"
                );
                if row.container_id.as_deref() != Some(container_id.as_str()) {
                    let _ = state.update_container_id(&row.run_id, &container_id);
                }
                let input = RunInput {
                    run_id: row.run_id.clone(),
                    issue_id: row.issue_id.clone(),
                    target: row.issue_id.clone(),
                    worker_command_sha256: row.worker_command_sha256.clone(),
                };
                let _ = teardown_container(
                    &input,
                    state.as_ref(),
                    &adapter,
                    &container_id,
                    &LifecycleTimeouts::from_config(cfg),
                    false,
                )
                .await;
            }
            Some(row) => {
                tracing::warn!(
                    event = "oci_reconcile_teardown",
                    run_id = %row.run_id,
                    container_id = %container_id,
                    row_state = %row.state,
                    reason = "terminal_row_container_lingers",
                    "startup reconciliation tearing down labeled container"
                );
                let input = RunInput {
                    run_id: row.run_id.clone(),
                    issue_id: row.issue_id.clone(),
                    target: row.issue_id.clone(),
                    worker_command_sha256: row.worker_command_sha256.clone(),
                };
                let _ = teardown_container(
                    &input,
                    state.as_ref(),
                    &adapter,
                    &container_id,
                    &LifecycleTimeouts::from_config(cfg),
                    false,
                )
                .await;
            }
            None => {
                tracing::warn!(
                    event = "oci_reconcile_teardown",
                    run_id = %run_id,
                    container_id = %container_id,
                    reason = "orphan_no_row",
                    "startup reconciliation tearing down labeled container"
                );
                let input = RunInput {
                    run_id,
                    issue_id: String::new(),
                    target: String::new(),
                    worker_command_sha256: String::new(),
                };
                let _ = teardown_container(
                    &input,
                    state.as_ref(),
                    &adapter,
                    &container_id,
                    &LifecycleTimeouts::from_config(cfg),
                    false,
                )
                .await;
            }
        }
    }

    // A non-terminal row whose labeled container is gone is safe to resolve
    // only after inspect confirms absence.  No rm result is assumed.
    for row in rows {
        if row.state == OciLifecycleState::Removed || seen_runs.contains(&row.run_id) {
            continue;
        }
        let _lifecycle_lock = match RunLifecycleLock::try_acquire(&adapter.state_dir, &row.run_id)?
        {
            Some(lock) => lock,
            None => {
                tracing::info!(
                    event = "oci_reconcile_skipped_active_lock",
                    run_id = %row.run_id,
                    row_state = %row.state,
                    "startup reconciliation skipping unresolved row owned by peer process"
                );
                continue;
            }
        };
        let absent = match row.container_id.as_deref() {
            Some(cid) => {
                confirm_absent(
                    &adapter,
                    cid,
                    Duration::from_secs(cfg.sandbox().reconcile_timeout_seconds),
                )
                .await
            }
            None if row.state != OciLifecycleState::PendingReconciliation => true,
            None => false,
        };
        if absent {
            let _ = state.update_state(&row.run_id, &OciLifecycleState::Removed);
        } else if row.state != OciLifecycleState::PendingReconciliation {
            let _ = state.update_state(&row.run_id, &OciLifecycleState::PendingReconciliation);
        }
    }
    Ok(())
}

async fn list_labeled_containers(
    adapter: &OciAdapter,
    daemon_id: &str,
) -> CaduceusResult<Vec<(String, String)>> {
    let ps = vec![
        adapter.binary.display().to_string(),
        "ps".to_string(),
        "-a".to_string(),
        "--filter".to_string(),
        format!("label={OCI_DAEMON_LABEL}={daemon_id}"),
        "--format".to_string(),
        format!("{{{{.ID}}}}\t{OCI_DAEMON_ID_DISCOVERY_TEMPLATE}\t{OCI_RUN_ID_PS_TEMPLATE}"),
    ];
    let ids = bounded_command(&ps, Duration::from_secs(30), "ps").await?;
    let mut result = Vec::new();
    for line in ids.lines().map(str::trim).filter(|line| !line.is_empty()) {
        let mut fields = line.splitn(3, '\t');
        let Some(container_id) = fields.next().map(str::trim) else {
            continue;
        };
        let Some(found_daemon_id) = fields.next().map(str::trim) else {
            continue;
        };
        let Some(run_id) = fields.next().map(str::trim) else {
            continue;
        };
        if !container_id.is_empty() && found_daemon_id == daemon_id && !run_id.is_empty() {
            result.push((container_id.to_string(), run_id.to_string()));
        }
    }
    Ok(result)
}

/// Find labeled containers with no live non-terminal row. The discovery
/// query uses the same quoted template as the reconciliation path.
#[doc(hidden)]
pub async fn find_orphans(
    cfg: &Config,
    state: &dyn OciRunState,
    daemon_id: &str,
) -> CaduceusResult<Vec<String>> {
    let adapter = OciAdapter::for_discovery(cfg, daemon_id);
    let containers = list_labeled_containers(&adapter, daemon_id).await?;
    let mut orphans = Vec::new();
    for (cid, run_id) in containers {
        match state.get(&run_id)? {
            Some(row) if !row.state.is_terminal() => {}
            _ => orphans.push(cid),
        }
    }
    Ok(orphans)
}

fn parse_exit_code(output: &str) -> i32 {
    output.trim().parse().unwrap_or(-1)
}

#[cfg(feature = "test-seams")]
#[doc(hidden)]
pub fn parse_exit_code_for_tests(output: &str) -> i32 {
    parse_exit_code(output)
}

#[cfg(feature = "test-seams")]
#[doc(hidden)]
pub fn discovery_template_for_tests() -> &'static str {
    OCI_RUN_ID_DISCOVERY_TEMPLATE
}

#[cfg(feature = "test-seams")]
#[doc(hidden)]
pub fn ps_run_template_for_tests() -> &'static str {
    OCI_RUN_ID_PS_TEMPLATE
}

#[cfg(feature = "test-seams")]
#[doc(hidden)]
pub fn daemon_discovery_template_for_tests() -> &'static str {
    OCI_DAEMON_ID_DISCOVERY_TEMPLATE
}

// Run labels use OCI_RUN_LABEL from sandbox_renderer directly.
