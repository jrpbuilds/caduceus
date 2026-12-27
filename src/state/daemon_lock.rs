use std::fs::{self, File, OpenOptions};
use std::path::Path;

use fs2::FileExt;

use crate::infra::error::CaduceusResult;

/// Filename of the maintenance lock (`<state_dir>/daemon.lock`).
/// Guards brief reap, recovery, worktree GC, SQLite migration/vacuum,
/// and operator review-mutation passes — not held for a whole tick
/// (short scheduler state transactions use `scheduler.lock`,
/// publication polls use `publish.lock` + atomic CAS, and OCI runs
/// use per-run `oci-runs/<run_id>/lifecycle.lock`).
pub const DAEMON_LOCK_FILENAME: &str = "daemon.lock";

/// Filename of the cross-process publication poll lock
/// (`<state_dir>/publish.lock`). Serializes publication polls
/// (strand reconciliation, sticky comment finalization, and check-lane
/// passes) alongside the atomic CAS in
/// `ReviewStore::claim_publication_cas`.
pub const PUBLISH_LOCK_FILENAME: &str = "publish.lock";

fn try_acquire_exclusive_lock(state_dir: &Path, filename: &str) -> CaduceusResult<Option<File>> {
    if !state_dir.exists() {
        fs::create_dir_all(state_dir)?;
    }
    let lock_path = state_dir.join(filename);
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)?;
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
