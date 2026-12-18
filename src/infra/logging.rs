//! Structured logging: tracing-subscriber setup.
//!
//! Caduceus emits two streams from one global tracing subscriber:
//!
//! * File — compact structured JSON lines under `<state_dir>/processor.log`,
//!   written through a non-blocking writer so worker heartbeats never
//!   stall on disk pressure. Size-based rotation (default 10 MiB × 5
//!   archives) keeps the log directory bounded; `log_max_bytes: 0` or
//!   `log_keep_files: 0` restores unbounded append.
//! * Stderr — human-readable warnings and errors, suitable for
//!   operators tailing the daemon in a terminal.
//!
//! [`init`] installs the global subscriber and returns a [`LogGuard`]
//! that owns the background writer. Dropping the guard flushes the
//! writer and tears down the subscriber.
//!
//! Initialisation is once per process. Subsequent calls to [`init`]
//! return [`CaduceusError::Config`] with a clear message so the cron
//! tick fails fast instead of silently forking two writers. Tests
//! that need to drive the subscriber in isolation use
//! [`init_for_test`], which is scoped to the supplied closure and does
//! not touch the global default.
//!
//! Secrets and environment-variable values are never logged. Use
//! [`redact`] to sanitise any user-supplied string before it reaches
//! the log stream.

use std::fs::{File, OpenOptions};
use std::io::{self, IsTerminal, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use chrono::Utc;

use crate::infra::config::{DEFAULT_LOG_KEEP_FILES, DEFAULT_LOG_MAX_BYTES};

use tracing_appender::non_blocking::WorkerGuard;
use tracing_subscriber::filter::{EnvFilter, LevelFilter};
use tracing_subscriber::fmt::format::FmtSpan;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::Layer;

use crate::infra::error::{CaduceusError, CaduceusResult};

/// Process-wide flag tracking whether [`init`] has run in this
/// process. The flag is sticky for the life of the process: once
/// tracing's global subscriber is installed, no further `try_init`
/// calls will ever succeed, so [`init`] must fast-fail.
static GLOBAL_INITIALISED: AtomicBool = AtomicBool::new(false);

/// Owned by the daemon. Dropping it flushes the background writer.
#[derive(Debug)]
pub struct LogGuard {
    _writer_guard: WorkerGuard,
    log_path: PathBuf,
}

/// Writes between rotation retries while `rotation_broken` is
/// latched. Gating bounds rename churn against a persistently
/// failing filesystem while still recovering from transients.
const ROTATION_RETRY_WRITES: u64 = 1024;

/// Append-only writer that rotates the live log by size.
///
/// Rotation is enabled only when both `max_bytes` and `keep_files`
/// are greater than zero. An existing live file is opened in append
/// mode and never truncated: the first write that finds the live
/// file already at or above `max_bytes` renames it to `{name}.1`
/// (shifting older archives) and starts a new live file. `0` in
/// either bound matches the pre-rotation unbounded-append behaviour.
///
/// One process should own a given log path. A cron tick and a
/// manual `caduceus run` can still overlap; before each write this
/// type checks that its handle still names the live path and reopens
/// that path when another process has rotated it. Two rotations in
/// the same instant can race — do not point two daemons at one
/// `log_path` on purpose.
///
/// A failed rotation degrades the writer instead of appending
/// without bound (L7). The writer notes the error once on stderr
/// per failure episode and queues a structured `WARN` line for
/// the log itself (#470), keeps appending while the live file is
/// under twice `max_bytes`, and retries rotation after a bounded
/// number of further writes. Past that bound records are dropped
/// (counted, with a backed-off stderr warning) until a retry
/// succeeds; recovery queues a structured recovered line carrying
/// the dropped count. `doctor` derives the degraded state from
/// the last failed/recovered pair in the log tail
/// ([`rotation_degraded`]).
///
/// Rotation only fires at record boundaries: while a partial
/// `write` is in flight (the non-blocking worker's `write_all` loop
/// has not yet consumed the record), the rotation check is
/// suppressed so a record can never split across the
/// live/archive boundary (#474).

#[derive(Debug)]
pub struct SizeRotatingWriter {
    path: PathBuf,
    max_bytes: u64,
    keep_files: u32,
    file: File,
    len: u64,
    /// Latched when a rotation (or resync) fails; cleared by a
    /// later successful retry. Appends continue either way.
    rotation_broken: bool,
    /// Whether the current failure episode was already announced
    /// on stderr; reset when rotation recovers.
    rotation_announced: bool,
    /// Writes since the last failed rotation attempt; gates retries.
    writes_since_retry: u64,
    /// True while a `write_all` caller is mid-record: the last
    /// `write` returned fewer bytes than it was given, so the
    /// remainder is still coming. Rotation (and rotation retry)
    /// is suppressed in this state (#474).
    partial_in_flight: bool,
    /// Rotation-failure WARN queued by `disable_rotation` (the
    /// error text); flushed into the log by `write` once the
    /// in-flight record completes (#470). Emitting a tracing
    /// event from inside `write` would re-enter this writer.
    pending_rotation_warn: Option<String>,
    /// Records dropped while degraded past the bound, this
    /// failure episode.
    dropped_records: u64,
    /// Dropped records since the last stderr backoff warning.
    dropped_since_warn: u64,
}

impl SizeRotatingWriter {
    /// Open *path* for append, creating it if missing. Parent
    /// directories must already exist. When `keep_files` is greater
    /// than zero, archives numbered above that cap are removed.
    pub fn open(path: &Path, max_bytes: u64, keep_files: u32) -> io::Result<Self> {
        if keep_files > 0 {
            prune_excess_archives(path, keep_files);
        }
        let file = OpenOptions::new().create(true).append(true).open(path)?;
        let len = file.metadata()?.len();
        Ok(Self {
            path: path.to_path_buf(),
            max_bytes,
            keep_files,
            file,
            len,
            rotation_broken: false,
            rotation_announced: false,
            writes_since_retry: 0,
            partial_in_flight: false,
            pending_rotation_warn: None,
            dropped_records: 0,
            dropped_since_warn: 0,
        })
    }

    fn rotation_configured(&self) -> bool {
        self.max_bytes > 0 && self.keep_files > 0
    }

    fn rotation_enabled(&self) -> bool {
        !self.rotation_broken && self.rotation_configured()
    }

    /// Live-file size ceiling while rotation is failing: twice
    /// the rotation size, so a degraded episode overshoots the
    /// configured bound by at most one `max_bytes` (plus one
    /// in-flight record) before writes start dropping.
    fn degraded_cap(&self) -> u64 {
        self.max_bytes.saturating_mul(2)
    }

    fn disable_rotation(&mut self, err: &io::Error) {
        if !self.rotation_announced {
            eprintln!(
                "caduceus: processor log rotation failing ({err}); bounding {} writes and retrying",
                self.path.display()
            );
            self.rotation_announced = true;
            // Queue the in-log structured WARN (#470 AC1). It is
            // flushed by `write` after the in-flight record
            // completes — never mid-record, and never via a
            // tracing event emitted from inside this writer.
            self.pending_rotation_warn = Some(err.to_string());
        }
        self.rotation_broken = true;
        self.writes_since_retry = 0;
    }

    /// Write the queued rotation-failure WARN as one JSON line
    /// directly to the log file, mirroring the fmt layer's shape
    /// (`timestamp` / `level` / `fields` / `target`). Best-effort:
    /// rotation is already failing, so a failed WARN write only
    /// loses the in-log signal, never records.
    fn flush_pending_rotation_warn(&mut self) {
        let Some(err) = self.pending_rotation_warn.take() else {
            return;
        };
        let value = serde_json::json!({
            "timestamp": Utc::now().format("%Y-%m-%dT%H:%M:%S%.6fZ").to_string(),
            "level": "WARN",
            "fields": {
                "message": "processor log rotation failed; writes are bounded and dropped beyond the bound until rotation recovers",
                "event": "log_rotation_failed",
                "error": redact(&err),
                "path": self.path.display().to_string(),
            },
            "target": "caduceus::logging",
        });
        let line = format!("{value}\n");
        if self.file.write_all(line.as_bytes()).is_ok() {
            self.len = self.len.saturating_add(line.len() as u64);
        }
    }

    /// If another process renamed the live file out from under this
    /// handle, reopen the live path and resync the size counter.
    fn resync_live_file(&mut self) {
        match std::fs::metadata(&self.path) {
            Ok(path_meta) => match self.file.metadata() {
                Ok(fd_meta) if same_file(&path_meta, &fd_meta) => {
                    if path_meta.len() > self.len {
                        self.len = path_meta.len();
                    }
                    return;
                }
                Ok(_) => {}
                Err(err) => {
                    self.disable_rotation(&err);
                    return;
                }
            },
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => {
                self.disable_rotation(&err);
                return;
            }
        }
        match OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
        {
            Ok(file) => {
                self.len = file.metadata().map(|meta| meta.len()).unwrap_or(0);
                self.file = file;
            }
            Err(err) => self.disable_rotation(&err),
        }
    }

    fn reopen_live(&mut self) -> io::Result<()> {
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)?;
        self.len = file.metadata()?.len();
        self.file = file;
        Ok(())
    }

    fn shift_archives(&self) -> io::Result<()> {
        let n = self.keep_files;
        let _ = std::fs::remove_file(archive_path(&self.path, n));
        for i in (1..n).rev() {
            let from = archive_path(&self.path, i);
            let to = archive_path(&self.path, i + 1);
            match std::fs::rename(&from, &to) {
                Ok(()) => {}
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                Err(err) => return Err(err),
            }
        }
        Ok(())
    }

    fn rotate(&mut self) -> io::Result<()> {
        self.file.flush()?;
        self.shift_archives()?;
        std::fs::rename(&self.path, archive_path(&self.path, 1))?;
        match self.reopen_live() {
            Ok(()) => Ok(()),
            Err(err) => {
                // The live path was renamed away. Recreate it so later
                // appends are not stuck on the archive inode.
                let _ = self.reopen_live();
                Err(err)
            }
        }
    }

    /// Write the recovery line after a successful retry,
    /// carrying how many records the degraded bound dropped.
    /// Best-effort like the failure WARN.
    fn flush_rotation_recovered(&mut self) {
        let dropped = std::mem::take(&mut self.dropped_records);
        self.dropped_since_warn = 0;
        let value = serde_json::json!({
            "timestamp": Utc::now().format("%Y-%m-%dT%H:%M:%S%.6fZ").to_string(),
            "level": "WARN",
            "fields": {
                "message": "processor log rotation recovered",
                "event": "log_rotation_recovered",
                "dropped_records": dropped,
                "path": self.path.display().to_string(),
            },
            "target": "caduceus::logging",
        });
        let line = format!("{value}\n");
        if self.file.write_all(line.as_bytes()).is_ok() {
            self.len = self.len.saturating_add(line.len() as u64);
        }
    }

    /// Retry a rotation a previous failure disabled. Success clears
    /// the broken latch (and re-arms the stderr announcement);
    /// failure stays latched without re-announcing.
    fn retry_rotation(&mut self) {
        match self.rotate() {
            Ok(()) => {
                self.rotation_broken = false;
                self.rotation_announced = false;
                // A failure marker queued before recovery (e.g.
                // stuck behind a partial write) lands first, so
                // the recovered marker stays the newest.
                self.flush_pending_rotation_warn();
                self.flush_rotation_recovered();
            }
            Err(err) => self.disable_rotation(&err),
        }
    }
}

/// Whether the log at `path` is in a rotation-failed (degraded)
/// episode: the newest `log_rotation_failed` marker in the file
/// has no later `log_rotation_recovered` marker after it.
///
/// Scans backwards from the end in chunks so the common case
/// (markers near the tail) stays cheap on multi-megabyte logs
/// while remaining correct however much was written since the
/// failure. A missing or unreadable file reports `false` —
/// degraded is a positive signal, never a guess.
pub fn rotation_degraded(path: &Path) -> bool {
    let Ok(mut file) = File::open(path) else {
        return false;
    };
    let Ok(len) = file.metadata().map(|m| m.len()) else {
        return false;
    };
    const CHUNK: u64 = 64 * 1024;
    let mut end = len;
    // Head of the already-scanned newer text, so a marker
    // spanning a chunk boundary is still matched whole.
    let mut newer_head = String::new();
    while end > 0 {
        let start = end.saturating_sub(CHUNK);
        if file.seek(SeekFrom::Start(start)).is_err() {
            return false;
        }
        let mut buf = vec![0u8; (end - start) as usize];
        if file.read_exact(&mut buf).is_err() {
            return false;
        }
        let mut text = String::from_utf8_lossy(&buf).into_owned();
        text.push_str(&newer_head);
        // The first marker found scanning older-ward is the
        // newest in the file: a failed marker with no recovered
        // marker after it (in this or newer text, already
        // scanned marker-free) means still degraded.
        if let Some(failed) = text.rfind("log_rotation_failed") {
            return match text.rfind("log_rotation_recovered") {
                Some(recovered) => failed > recovered,
                None => true,
            };
        }
        if text.rfind("log_rotation_recovered").is_some() {
            return false;
        }
        newer_head = text.chars().take(32).collect();
        end = start;
    }
    false
}

impl Write for SizeRotatingWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        // Suppress the resync reopen as well as rotation while a
        // partial write is in flight: if another process rotated
        // the live file mid-record, resyncing here would reopen
        // the fresh live path and land this record's tail there
        // while its head sits in the archive (#474). The
        // remainder finishes in the current handle; resync defers
        // to the next record boundary.
        if !self.partial_in_flight && self.rotation_enabled() {
            self.resync_live_file();
        }
        if !self.partial_in_flight && self.rotation_configured() && self.len >= self.max_bytes {
            if self.rotation_broken {
                self.writes_since_retry = self.writes_since_retry.saturating_add(1);
                if self.writes_since_retry >= ROTATION_RETRY_WRITES {
                    self.writes_since_retry = 0;
                    self.retry_rotation();
                }
            } else if let Err(err) = self.rotate() {
                self.disable_rotation(&err);
            }
        }
        // Degraded bound: while rotation is failing the live
        // file may grow to twice the rotation size; beyond that,
        // records are dropped — counted, with a backed-off
        // stderr warning — instead of appending without bound.
        // Dropped writes already advanced the retry gate above,
        // so recovery probes continue while dropping. Mid-record
        // remainders always finish their record (the
        // `partial_in_flight` guard above), overshooting the
        // bound by at most one record.
        if !self.partial_in_flight
            && self.rotation_broken
            && self.rotation_configured()
            && self.len >= self.degraded_cap()
        {
            self.dropped_records = self.dropped_records.saturating_add(1);
            self.dropped_since_warn = self.dropped_since_warn.saturating_add(1);
            if self.dropped_since_warn >= ROTATION_RETRY_WRITES {
                self.dropped_since_warn = 0;
                eprintln!(
                    "caduceus: processor log rotation still failing; dropped {} record(s) so far to keep {} bounded",
                    self.dropped_records,
                    self.path.display()
                );
            }
            // The queued failure marker must land even when
            // every record is dropped: doctor derives the
            // degraded state from it, and a marker replayed
            // after recovery would read as still-degraded.
            self.flush_pending_rotation_warn();
            return Ok(buf.len());
        }
        let n = self.file.write(buf)?;
        self.len = self.len.saturating_add(n as u64);
        self.partial_in_flight = n < buf.len();
        if !self.partial_in_flight {
            self.flush_pending_rotation_warn();
        }
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

/// Delete `processor.log.{keep+1}` and above so a lowered
/// `log_keep_files` takes effect on open. Missing indices are
/// skipped (a gap must not strand higher archives); the sweep stops
/// after a run of consecutive missing numbers or on any other
/// error. `keep_files == 0` is not called: disabling rotation leaves
/// existing archives in place.
fn prune_excess_archives(path: &Path, keep_files: u32) {
    const SWEEP_LIMIT: u32 = 4096;
    const MAX_CONSECUTIVE_MISSING: u32 = 8;
    let start = keep_files.saturating_add(1);
    let end = start.saturating_add(SWEEP_LIMIT);
    let mut consecutive_missing = 0u32;
    for n in start..end {
        match std::fs::remove_file(archive_path(path, n)) {
            Ok(()) => consecutive_missing = 0,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                consecutive_missing += 1;
                if consecutive_missing > MAX_CONSECUTIVE_MISSING {
                    break;
                }
            }
            Err(_) => break,
        }
    }
}

fn same_file(path_meta: &std::fs::Metadata, fd_meta: &std::fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        path_meta.dev() == fd_meta.dev() && path_meta.ino() == fd_meta.ino()
    }
    #[cfg(not(unix))]
    {
        let _ = (path_meta, fd_meta);
        true
    }
}

/// `{file_name}.{n}` beside *path* (e.g. `processor.log.1`).
pub fn archive_path(path: &Path, n: u32) -> PathBuf {
    let mut name = path
        .file_name()
        .map(|n| n.to_os_string())
        .unwrap_or_else(|| "processor.log".into());
    name.push(format!(".{n}"));
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join(name),
        _ => PathBuf::from(name),
    }
}

/// Initialise the global structured logging subscriber.
///
/// On success the file's parent directories are created with mode
/// 0700 (the same secure mode the daemon's state dirs use) and the
/// log file itself is appended to. The caller receives a [`LogGuard`]
/// that keeps the background writer alive; dropping the guard
/// flushes pending events and shuts the writer down.
///
/// Once tracing's global subscriber is set (the first successful
/// call) it cannot be replaced for the remainder of the process;
/// subsequent calls to [`init`] return
/// `CaduceusError::Config("logging already initialised")`. Tests
/// that need isolated subscribers must use [`init_for_test`].
pub fn init(log_path: &Path) -> CaduceusResult<LogGuard> {
    init_with_rotation(log_path, DEFAULT_LOG_MAX_BYTES, DEFAULT_LOG_KEEP_FILES)
}

/// Initialise the global subscriber with explicit size-rotation
/// bounds. `max_bytes == 0` or `keep_files == 0` disables rotation.
pub fn init_with_rotation(
    log_path: &Path,
    max_bytes: u64,
    keep_files: u32,
) -> CaduceusResult<LogGuard> {
    if GLOBAL_INITIALISED.load(Ordering::SeqCst) {
        return Err(CaduceusError::Config(
            "logging already initialised (call init_for_test in unit tests)".to_string(),
        ));
    }
    if let Some(parent) = log_path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
            let _ = set_dir_mode_0700(parent);
        }
    }
    let file = SizeRotatingWriter::open(log_path, max_bytes, keep_files).inspect_err(|_| {
        // A failed open does not install a global subscriber, so
        // we deliberately do NOT flip GLOBAL_INITIALISED here.
    })?;
    let (file_writer, file_guard) = tracing_appender::non_blocking(file);
    let stderr_is_terminal = std::io::stderr().is_terminal();

    let env_filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("caduceus=info,info"));

    let file_layer = tracing_subscriber::fmt::layer()
        .json()
        .with_current_span(true)
        .with_span_list(false)
        .with_writer(file_writer)
        .with_filter(LevelFilter::DEBUG);

    let stderr_layer = tracing_subscriber::fmt::layer()
        .with_writer(std::io::stderr)
        .with_ansi(stderr_is_terminal)
        .with_target(false)
        .with_level(true);

    let result = tracing_subscriber::registry()
        .with(env_filter)
        .with(stderr_layer)
        .with(file_layer)
        .try_init();

    if let Err(err) = result {
        // Tracing already has a global default installed (e.g. from
        // a previous test). Mark ourselves as initialised so we
        // fast-fail the next call without re-entering ``try_init``.
        GLOBAL_INITIALISED.store(true, Ordering::SeqCst);
        return Err(CaduceusError::Config(format!(
            "logging already initialised: {err}"
        )));
    }

    GLOBAL_INITIALISED.store(true, Ordering::SeqCst);
    Ok(LogGuard {
        _writer_guard: file_guard,
        log_path: log_path.to_path_buf(),
    })
}

/// Test-only helper. Runs *body* with a structured logging subscriber
/// scoped to this thread. The subscriber is never installed as the
/// global default, so tests may call this multiple times in
/// parallel.
pub fn init_for_test<F, R>(log_path: &Path, body: F) -> CaduceusResult<R>
where
    F: FnOnce() -> R,
{
    if let Some(parent) = log_path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    // Tests capture a single live file; do not rotate under them.
    let file = SizeRotatingWriter::open(log_path, 0, 0)?;
    let (writer, guard) = tracing_appender::non_blocking(file);

    let subscriber = build_test_subscriber(writer);
    let _enter = tracing::subscriber::with_default(subscriber, body);
    drop(guard);
    Ok(_enter)
}

/// Build a subscriber that writes JSON lines to *writer*. Tests
/// drive this directly when they need to inspect a span of emitted
/// events; the public [`init_for_test`] wraps it in a thread-local
/// scope.
pub fn build_test_subscriber<W>(writer: W) -> impl tracing::Subscriber + Send + Sync
where
    W: for<'a> tracing_subscriber::fmt::MakeWriter<'a> + Send + Sync + 'static,
{
    let file_layer = tracing_subscriber::fmt::layer()
        .json()
        .with_writer(writer)
        .with_span_events(FmtSpan::CLOSE)
        .with_filter(LevelFilter::TRACE);
    tracing_subscriber::registry().with(file_layer)
}

/// Sanitise *value* before it reaches a log line. Replaces
/// ``GITHUB_TOKEN=...`` / ``GH_TOKEN=...`` / ``CADUCEUS_GITHUB_TOKEN=...``
/// assignments (bare or quoted) with the literal ``<redacted>`` while
/// keeping the variable name intact so operators can still see which
/// field was leaked.
///
/// Empty input is returned unchanged. Strings that contain no
/// recognised credential-shaped substring are returned verbatim.
pub fn redact(value: &str) -> String {
    if value.is_empty() {
        return value.to_string();
    }
    // Env-file path pattern (`caduceus_env_*.env`): the
    // daemon-private env file holds the assembled worker environment
    // at rest, so its path is never loggable content — replace the
    // whole token before any other redaction.
    let mut redacted = redact_env_file_paths(value);
    // Value pass first (B11): mirror `scrub` so log lines and
    // Debug renders cannot diverge on a bare echoed secret.
    redacted = crate::infra::error::redact_registered_values(&redacted);
    for needle in [
        "GITHUB_TOKEN",
        "CADUCEUS_GITHUB_TOKEN",
        "GH_TOKEN",
        "CADUCEUS_LLM_API_KEY",
    ] {
        let mut search_from = 0usize;
        while let Some(pos) = redacted[search_from..].find(needle) {
            let abs = search_from + pos;
            // Skip if needle is part of a larger identifier (e.g.
            // ``MY_GITHUB_TOKEN``). The set of denied names is
            // small; we conservatively require a non-identifier
            // boundary on the left.
            if abs > 0 {
                let prev = redacted.as_bytes()[abs - 1];
                if prev.is_ascii_alphanumeric() || prev == b'_' {
                    search_from = abs + needle.len();
                    continue;
                }
            }
            let after = abs + needle.len();
            // Skip whitespace and an optional `=` / `:` between the
            // name and the value.
            let mut cursor = after;
            while cursor < redacted.len() && redacted.as_bytes()[cursor] == b' ' {
                cursor += 1;
            }
            if cursor < redacted.len() && redacted.as_bytes()[cursor] == b'=' {
                cursor += 1;
                while cursor < redacted.len() && redacted.as_bytes()[cursor] == b' ' {
                    cursor += 1;
                }
            }
            let value_start = cursor;
            let value_end = advance_to_end_of_value(&redacted, value_start);
            redacted.replace_range(value_start..value_end, "<redacted>");
            search_from = value_start + "<redacted>".len();
        }
    }
    redacted
}

/// Replace every `caduceus_env_*.env` path token with `<redacted>`
///. The env file carries the assembled OCI environment
/// at rest, so its path must never be mistaken for loggable content;
/// only the random file name is replaced — the daemon-private run
/// directory prefix carries no secret. A `caduceus_env_` prefix whose
/// `.env` suffix never arrives is redacted to the end of the token.
fn redact_env_file_paths(value: &str) -> String {
    const NEEDLE: &str = "caduceus_env_";
    const SUFFIX: &str = ".env";
    let mut out = value.to_string();
    let mut search_from = 0usize;
    while let Some(pos) = out[search_from..].find(NEEDLE) {
        let start = search_from + pos;
        let end = match out[start..].find(SUFFIX) {
            Some(rel) => start + rel + SUFFIX.len(),
            None => out.len(),
        };
        out.replace_range(start..end, "<redacted>");
        search_from = start + "<redacted>".len();
    }
    out
}

fn advance_to_end_of_value(s: &str, start: usize) -> usize {
    let bytes = s.as_bytes();
    if start >= bytes.len() {
        return start;
    }
    let first = bytes[start];
    if first == b'"' || first == b'\'' {
        // Quoted value — scan for the matching close quote, ignoring
        // backslash escapes. We only need a coarse match; logs are
        // not parsed.
        let quote = first;
        let mut i = start + 1;
        while i < bytes.len() {
            if bytes[i] == b'\\' && i + 1 < bytes.len() {
                i += 2;
                continue;
            }
            if bytes[i] == quote {
                return i + 1;
            }
            i += 1;
        }
        return bytes.len();
    }
    // Bare value — scan until whitespace, comma, semicolon, closing
    // brace, or end of string.
    let mut i = start;
    while i < bytes.len() {
        match bytes[i] {
            b' ' | b'\t' | b'\n' | b'\r' | b',' | b';' | b'}' | b']' => break,
            _ => i += 1,
        }
    }
    i
}

/// Best-effort mode tightening for an existing directory. Returns
/// `true` when the chmod succeeded or was already secure, `false`
/// when the kernel refused (e.g. a read-only filesystem). Used by
/// [`init`] to keep newly-created log directories consistent with
/// the daemon's state-dir contract.
fn set_dir_mode_0700(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    match std::fs::metadata(path) {
        Ok(meta) if meta.is_dir() => {
            let mut perms = meta.permissions();
            perms.set_mode(0o700);
            std::fs::set_permissions(path, perms).is_ok()
        }
        _ => false,
    }
}

/// Convenience: emit a structured info event tagged with the daemon's
/// standard fields. The redaction layer lives one level up —
/// operators must wrap secret-shaped values with [`redact`].
#[macro_export]
macro_rules! caduceus_info {
    ($($arg:tt)+) => { tracing::info!($($arg)+) }
}

/// Convenience: emit a structured warning event. Stderr also picks
/// it up.
#[macro_export]
macro_rules! caduceus_warn {
    ($($arg:tt)+) => { tracing::warn!($($arg)+) }
}

/// Convenience: emit a structured error event. Stderr also picks
/// it up.
#[macro_export]
macro_rules! caduceus_error {
    ($($arg:tt)+) => { tracing::error!($($arg)+) }
}

/// Test-only: check whether [`init`] has been called in this
/// process. Useful for asserting that a guard drop clears the flag.
pub fn is_initialised() -> bool {
    GLOBAL_INITIALISED.load(Ordering::SeqCst)
}

/// Test-only: no-op kept for source-compatibility with existing
/// tests. The global flag is sticky for the life of the process;
/// once tracing has a global default installed, even dropping the
/// daemon's guard cannot unset it. Tests that want a clean slate
/// must run in a fresh process.
pub fn reset_for_test() {
    // Intentionally a no-op. Documenting here so callers do not
    // expect this to undo a successful ``init``.
}

impl LogGuard {
    /// Absolute path of the log file this guard owns. Tests use
    /// this to locate the file when asserting content.
    pub fn log_path(&self) -> &Path {
        &self.log_path
    }
}
