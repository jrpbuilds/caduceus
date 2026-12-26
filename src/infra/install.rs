//! Atomic file installation — the shared write primitive for migration,
//! recovery, and metadata.
//!
//! Every caller that replaces a file (state, metadata, config) must go
//! through this module so that interruption does not leave a truncated
//! or partially-written file in the active path.
//!
//! The algorithm is:
//!
//! 1. Write a temporary file next to the target (same directory, same
//!    filesystem so the rename is atomic).
//! 2. Sync the temporary file's data and metadata to storage.
//! 3. Rename the temporary file over the target (POSIX `rename(2)` is
//!    atomic on the same filesystem).
//! 4. Sync the target directory so the rename is durable after a crash.
//!
//! If the caller is interrupted between steps 1 and 2, the temporary
//! file is left behind. [`recover_temp_artifacts`] cleans up orphans
//! from a previous interrupted call.

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::infra::error::CaduceusResult;

/// Write `data` to `path` atomically: write to a temp file, sync, then
/// rename over the target. The temp file is created in the same
/// directory as `path` so the rename is guaranteed to be on the same
/// filesystem.
///
/// On success the target file is fully written and durable. On failure
/// the target file is left unchanged and the temp file may remain (see
/// [`recover_temp_artifacts`]).
///
/// The temp file name is `<target>.tmp.<8-char-hex>`. The hex suffix
/// reduces collision risk when two callers write the same target
/// concurrently (the daemon lock prevents this in practice, but the
/// temp name is still unique per call).
pub fn atomic_write(path: &Path, data: &[u8]) -> CaduceusResult<()> {
    let dir = path.parent().ok_or_else(|| {
        crate::infra::error::CaduceusError::Io(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("path has no parent directory: {}", path.display()),
        ))
    })?;

    // Ensure the parent directory exists.
    fs::create_dir_all(dir).map_err(|e| {
        crate::infra::error::CaduceusError::Io(io::Error::new(
            e.kind(),
            format!(
                "cannot create parent directory for atomic write: {}",
                path.display()
            ),
        ))
    })?;

    let tmp_path = temp_path(path);
    let mut tmp = fs::File::create(&tmp_path).map_err(|e| {
        crate::infra::error::CaduceusError::Io(io::Error::new(
            e.kind(),
            format!(
                "cannot create temp file for atomic write: {}",
                tmp_path.display()
            ),
        ))
    })?;

    tmp.write_all(data).map_err(|e| {
        crate::infra::error::CaduceusError::Io(io::Error::new(
            e.kind(),
            format!("cannot write data to temp file: {}", tmp_path.display()),
        ))
    })?;

    // Flush data to storage.
    tmp.sync_all().map_err(|e| {
        crate::infra::error::CaduceusError::Io(io::Error::new(
            e.kind(),
            format!("cannot sync temp file: {}", tmp_path.display()),
        ))
    })?;

    // Drop the file handle before the rename (Windows would need
    // this; on Unix it's good practice).
    drop(tmp);

    // Atomic rename over the target.
    fs::rename(&tmp_path, path).map_err(|e| {
        crate::infra::error::CaduceusError::Io(io::Error::new(
            e.kind(),
            format!(
                "cannot rename temp file to target: {} -> {}",
                tmp_path.display(),
                path.display()
            ),
        ))
    })?;

    // Sync the directory so the rename is durable. This is a
    // best-effort step — if the directory cannot be opened, we
    // still report success because the rename itself completed.
    if let Ok(dir_file) = fs::File::open(dir) {
        let _ = dir_file.sync_all();
    }

    Ok(())
}

/// Maximum candidate temp names minted per [`atomic_write_0600`]
/// call before giving up (collision/symlink-plant retry bound).
const ATOMIC_WRITE_0600_MAX_ATTEMPTS: usize = 16;

/// Write `data` to `path` atomically with the temp file born mode
/// 0600 — the 0600 sibling of [`atomic_write`] for files that must
/// never exist with looser permissions, even briefly. The temp is
/// created `create_new` + `O_NOFOLLOW` at mode 0600 (no
/// chmod-after-write window), written, synced, renamed over the
/// target, and the directory synced. A pre-planted file or symlink
/// at a temp candidate name is never followed or reused: the open
/// fails and the next candidate is tried (bounded). Temp names
/// are `<target>.tmp.<16 hex>` (first 8 bytes of a fresh ULID,
/// hex-encoded) so [`recover_temp_artifacts`] owns orphans from
/// interrupted calls. The rename replaces a symlink planted at
/// `path` itself rather than writing through it.
pub fn atomic_write_0600(path: &Path, data: &[u8]) -> CaduceusResult<()> {
    atomic_write_0600_inner(path, data, ulid_temp_suffix)
}

/// Test seam: [`atomic_write_0600`] with a deterministic candidate
/// suffix sequence, so the collision/plant retry path can be
/// exercised without depending on ULID collisions. Suffixes are
/// consumed in order; exhausting them falls back to fresh ULID
/// suffixes (pass enough hostile candidates to exhaust instead).
#[cfg(feature = "test-seams")]
#[doc(hidden)]
pub fn atomic_write_0600_with_suffixes_for_tests(
    path: &Path,
    data: &[u8],
    suffixes: &[String],
) -> CaduceusResult<()> {
    let mut index = 0usize;
    atomic_write_0600_inner(path, data, || {
        let suffix = suffixes
            .get(index)
            .cloned()
            .unwrap_or_else(ulid_temp_suffix);
        index += 1;
        suffix
    })
}

/// First 8 bytes of a fresh ULID, hex-encoded: 16 hex chars, the
/// shape [`recover_temp_artifacts`] recognises after `.tmp.`.
fn ulid_temp_suffix() -> String {
    ulid::Ulid::generate().to_bytes()[..8]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Process-wide count of [`atomic_write_0600_inner`] attempts
/// (test seam: coalesced-flush pins assert exactly one write per
/// tick; production code never reads it).
static ATOMIC_WRITE_0600_CALLS: AtomicU64 = AtomicU64::new(0);

#[cfg(feature = "test-seams")]
#[doc(hidden)]
pub fn atomic_write_0600_calls_for_tests() -> u64 {
    ATOMIC_WRITE_0600_CALLS.load(Ordering::SeqCst)
}

fn atomic_write_0600_inner(
    path: &Path,
    data: &[u8],
    mut next_suffix: impl FnMut() -> String,
) -> CaduceusResult<()> {
    ATOMIC_WRITE_0600_CALLS.fetch_add(1, Ordering::SeqCst);
    use std::os::unix::fs::OpenOptionsExt;

    let dir = path.parent().ok_or_else(|| {
        crate::infra::error::CaduceusError::Io(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("path has no parent directory: {}", path.display()),
        ))
    })?;
    fs::create_dir_all(dir).map_err(|e| {
        crate::infra::error::CaduceusError::Io(io::Error::new(
            e.kind(),
            format!(
                "cannot create parent directory for atomic write: {}",
                path.display()
            ),
        ))
    })?;

    let file_name = path
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".to_string());
    for _ in 0..ATOMIC_WRITE_0600_MAX_ATTEMPTS {
        let tmp_path = dir.join(format!("{file_name}.tmp.{}", next_suffix()));
        let mut options = fs::OpenOptions::new();
        options
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW);
        let mut tmp = match options.open(&tmp_path) {
            Ok(file) => file,
            // Candidate already exists, or a symlink is planted
            // there (ELOOP under O_NOFOLLOW): never reuse it —
            // mint the next candidate.
            Err(e)
                if e.kind() == io::ErrorKind::AlreadyExists
                    || e.raw_os_error() == Some(libc::ELOOP) =>
            {
                continue;
            }
            Err(e) => {
                return Err(crate::infra::error::CaduceusError::Io(io::Error::new(
                    e.kind(),
                    format!(
                        "cannot create temp file for atomic write: {}",
                        tmp_path.display()
                    ),
                )));
            }
        };
        let written = tmp.write_all(data).and_then(|()| tmp.sync_all());
        if let Err(e) = written {
            drop(tmp);
            let _ = fs::remove_file(&tmp_path);
            return Err(crate::infra::error::CaduceusError::Io(io::Error::new(
                e.kind(),
                format!(
                    "cannot write temp file for atomic write: {}",
                    tmp_path.display()
                ),
            )));
        }
        drop(tmp);
        if let Err(e) = fs::rename(&tmp_path, path) {
            let _ = fs::remove_file(&tmp_path);
            return Err(crate::infra::error::CaduceusError::Io(io::Error::new(
                e.kind(),
                format!(
                    "cannot rename temp file to target: {} -> {}",
                    tmp_path.display(),
                    path.display()
                ),
            )));
        }
        if let Ok(dir_file) = fs::File::open(dir) {
            let _ = dir_file.sync_all();
        }
        return Ok(());
    }
    Err(crate::infra::error::CaduceusError::Other(format!(
        "cannot create a unique temp file next to {} after \
         {ATOMIC_WRITE_0600_MAX_ATTEMPTS} attempts",
        path.display()
    )))
}

/// Generate a unique temp file path next to `path`.
fn temp_path(path: &Path) -> PathBuf {
    use std::time::{SystemTime, UNIX_EPOCH};
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let suffix = format!("{:016x}", nonce);
    let mut result = path.to_path_buf();
    let stem = format!(
        "{}.tmp.{}",
        path.file_name()
            .map(|s| s.to_string_lossy())
            .unwrap_or_else(|| std::borrow::Cow::Borrowed("file")),
        suffix
    );
    result.set_file_name(&stem);
    result
}

/// Remove orphaned temp files from a previous interrupted
/// [`atomic_write`] call. Returns the number of removed files.
///
/// A temp file is recognised as `<target>.tmp.<hex>` where `<target>`
/// is any file that already exists in the directory. If no target
/// exists, the temp file is still removed (it's an orphan regardless).
///
/// This is safe to call at any time — it only removes files whose
/// names match the `.tmp.<hex>` pattern.
pub fn recover_temp_artifacts(dir: &Path) -> CaduceusResult<usize> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Ok(0);
    };

    let mut removed = 0usize;
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        // Match pattern: any file ending with .tmp.<hex>
        if let Some(rest) = name.rfind(".tmp.") {
            let hex_part = &name[rest + 5..]; // after ".tmp."
            if hex_part.len() == 16 && hex_part.chars().all(|c| c.is_ascii_hexdigit()) {
                let _ = fs::remove_file(&path);
                removed += 1;
            }
        }
    }

    Ok(removed)
}
