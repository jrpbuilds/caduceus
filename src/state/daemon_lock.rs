use std::fs::{self, File, OpenOptions};
use std::path::Path;

use fs2::FileExt;

use crate::infra::error::CaduceusResult;

/// Filename of the maintenance lock (`<state_dir>/daemon.lock`).
/// Guards brief reap, recovery, worktree GC, SQLite migration/vacuum,
/// and operator review-mutation passes — not held for a whole tick
/// (the tick holds `scheduler.lock` instead, publication polls use
/// `publish.lock` + atomic CAS, and OCI runs use per-run
/// `oci-runs/<run_id>/lifecycle.lock`).
pub const DAEMON_LOCK_FILENAME: &str = "daemon.lock";

/// Filename of the long-lived loop lock (`<state_dir>/loop.lock`).
/// Every `run --loop` process holds a shared flock on it for its
/// whole lifetime: between iterations the tick-scoped
/// `scheduler.lock` is dropped while in-flight workers and the
/// pool's cached lease-store connection keep `state.db` open, so
/// vacuum/migration require the exclusive flock instead — any
/// live loop (including a second overlapping one) blocks the swap.
pub const LOOP_LOCK_FILENAME: &str = "loop.lock";

/// Filename of the cross-process publication poll lock
/// (`<state_dir>/publish.lock`). Serializes publication polls
/// (strand reconciliation, sticky comment finalization, and check-lane
/// passes) alongside the atomic CAS in
/// `ReviewStore::claim_publication_cas`.
pub const PUBLISH_LOCK_FILENAME: &str = "publish.lock";

fn open_lock_file(state_dir: &Path, filename: &str) -> CaduceusResult<File> {
    if !state_dir.exists() {
        fs::create_dir_all(state_dir)?;
    }
    let lock_path = state_dir.join(filename);
    Ok(OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)?)
}

fn try_acquire_exclusive_lock(state_dir: &Path, filename: &str) -> CaduceusResult<Option<File>> {
    let file = open_lock_file(state_dir, filename)?;
    match file.try_lock_exclusive() {
        Ok(()) => Ok(Some(file)),
        Err(err)
            if err.kind() == std::io::ErrorKind::WouldBlock
                || err.kind() == std::io::ErrorKind::AlreadyExists =>
        {
            // Either another process holds the lock (`WouldBlock`) or
            // flock is not implemented on this platform (`AlreadyExists`
            // is fs2's fallback for `try_lock_exclusive`).
            Ok(None)
        }
        Err(err) => Err(err.into()),
    }
}

/// Nonblocking exclusive `flock` on `<state_dir>/daemon.lock`. Held
/// for brief reap, recovery, worktree GC, SQLite migration/vacuum,
/// and operator mutation passes; the OS releases the lock when the
/// descriptor drops. The lock file stays on disk so subsequent
/// callers reuse the same inode.
#[derive(Debug)]
pub struct DaemonLock {
    file: File,
}

impl DaemonLock {
    /// Attempt to take `daemon.lock`. Returns `Ok(None)` when another
    /// process already holds it, `Ok(Some(lock))` when acquired, and
    /// an error only on I/O failure.
    pub fn try_acquire(state_dir: &Path) -> CaduceusResult<Option<Self>> {
        Ok(try_acquire_exclusive_lock(state_dir, DAEMON_LOCK_FILENAME)?.map(|file| Self { file }))
    }
}

impl Drop for DaemonLock {
    fn drop(&mut self) {
        if let Err(err) = self.file.unlock() {
            // The OS will reap the flock when the fd closes, so a
            // failed unlock is informational only.
            tracing::debug!(error = %err, "daemon lock unlock failed; OS will reap");
        }
    }
}

/// `flock` on `<state_dir>/loop.lock`: shared while a `run --loop`
/// process lives, exclusive while vacuum/migration runs (see
/// [`LOOP_LOCK_FILENAME`]).
#[derive(Debug)]
pub struct LoopLock {
    file: File,
}

impl LoopLock {
    /// Nonblocking exclusive take, for vacuum/migration: `Ok(None)`
    /// while any loop process holds the shared flock.
    pub fn try_acquire(state_dir: &Path) -> CaduceusResult<Option<Self>> {
        Ok(try_acquire_exclusive_lock(state_dir, LOOP_LOCK_FILENAME)?.map(|file| Self { file }))
    }

    /// Blocking shared take, for a long-lived loop process: any
    /// number of loops may hold it at once (rolling restarts
    /// overlap), and it waits only while a vacuum/migration holds
    /// the exclusive flock.
    pub fn acquire_shared(state_dir: &Path) -> CaduceusResult<Self> {
        let file = open_lock_file(state_dir, LOOP_LOCK_FILENAME)?;
        file.lock_shared()?;
        Ok(Self { file })
    }
}

impl Drop for LoopLock {
    fn drop(&mut self) {
        if let Err(err) = self.file.unlock() {
            tracing::debug!(error = %err, "loop lock unlock failed; OS will reap");
        }
    }
}

/// Nonblocking exclusive `flock` on `<state_dir>/publish.lock`. Held
/// across a publication poll (`reconcile_interrupted_publications`,
/// due sticky finalizations, and check-lane passes) so peer processes
/// skip cleanly instead of racing or falsely reconciling a live
/// `Publishing` row. The OS releases the lock on drop or crash.
#[derive(Debug)]
pub struct PublishLock {
    file: File,
}

impl PublishLock {
    /// Attempt to take `publish.lock`. Returns `Ok(None)` when a peer
    /// process is already draining due publications, `Ok(Some(lock))`
    /// when acquired, and an error only on I/O failure.
    pub fn try_acquire(state_dir: &Path) -> CaduceusResult<Option<Self>> {
        Ok(try_acquire_exclusive_lock(state_dir, PUBLISH_LOCK_FILENAME)?.map(|file| Self { file }))
    }
}

impl Drop for PublishLock {
    fn drop(&mut self) {
        if let Err(err) = self.file.unlock() {
            tracing::debug!(error = %err, "publish lock unlock failed; OS will reap");
        }
    }
}
