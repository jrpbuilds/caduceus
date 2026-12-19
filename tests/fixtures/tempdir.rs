//! Shared tempdir helper for the test suite (issue #269).
//!
//! Every test that needs a scratch directory under `std::env::temp_dir()`
//! must use one of these helpers instead of rolling its own. The old
//! per-file helpers derived uniqueness from
//! `SystemTime::now().duration_since(UNIX_EPOCH).as_nanos()`, which
//! collides on the coarse-clock macOS runner (~1 us resolution): two
//! parallel tests observe the same nanosecond, produce the same path,
//! and race on the same directory (proven torn git trees in PR #254).
//!
//! Cleanup (#752): every dir created through `tempdir` is registered
//! in a process-wide list removed at process exit via `libc::atexit`
//! (runs on normal test-harness exit and panic-unwind exit; SIGKILL
//! cannot be covered by any in-process hook). A lockfile-guarded
//! sweep on first use removes leftovers from killed processes
//! (dead pid encoded in the dir name), so even killed runs converge
//! to zero litter on the next run. Best-effort throughout: cleanup
//! errors never fail a test.
#![allow(dead_code)] // not every test binary that includes fixtures uses both fns

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, Once, OnceLock};

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn registry() -> &'static Mutex<Vec<PathBuf>> {
    static REGISTRY: OnceLock<Mutex<Vec<PathBuf>>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(Vec::new()))
}

fn lock_registry() -> std::sync::MutexGuard<'static, Vec<PathBuf>> {
    registry()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

static CLEANUP_INIT: Once = Once::new();

/// Register exit cleanup + run the stale sweep exactly once per
/// process, on first `tempdir` use.
fn ensure_cleanup_registered() {
    CLEANUP_INIT.call_once(|| {
        // SAFETY: `cleanup_at_exit` is a plain fn with no captures;
        // it only locks the registry and removes registered dirs.
        unsafe {
            libc::atexit(cleanup_at_exit);
        }
        sweep_stale_tempdirs();
    });
}

extern "C" fn cleanup_at_exit() {
    cleanup_registered_tempdirs();
}

/// Remove every dir registered by this process. Idempotent; also
/// the body `atexit` runs at process exit.
pub fn cleanup_registered_tempdirs() {
    let dirs: Vec<PathBuf> = std::mem::take(&mut *lock_registry());
    for dir in dirs {
        let _ = std::fs::remove_dir_all(dir);
    }
}

/// Remove one registered dir now (test seam; atexit uses the full
/// drain). Unregisters first so exit cleanup cannot double-remove.
pub fn cleanup_tempdir_path(path: &Path) {
    lock_registry().retain(|p| p.as_path() != path);
    let _ = std::fs::remove_dir_all(path);
}

/// Remove `caduceus-test-*` dirs whose embedded pid is dead
/// (killed test processes whose atexit never ran), plus stale
/// sweep lockfiles. Lockfile-guarded: exactly one live process
/// sweeps at a time; others return immediately. Best-effort.
pub fn sweep_stale_tempdirs() {
    sweep_stale_tempdirs_inner(false);
}

/// Test seam: sweep regardless of the freshness stamp/lockfile
/// (parallel test processes would otherwise race the stamp).
/// Removal itself is idempotent — concurrent sweeps of the same
/// stale dir just error-and-ignore on the loser's side.
pub fn sweep_stale_tempdirs_forced() {
    sweep_stale_tempdirs_inner(true);
}

fn sweep_stale_tempdirs_inner(forced: bool) {
    let base = std::env::temp_dir();
    // Fixed name: mutual exclusion only works if every process
    // contends on the SAME lockfile (a per-pid name never
    // collides — the attempt-1 live hang, 2026-12-19).
    let lock_path = base.join("caduceus-test-sweep.lock");
    // Forced (test seam): skip stamp/lock entirely; removals
    // below are idempotent under concurrent sweeps.
    let acquired = if forced {
        Ok(())
    } else {
        std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&lock_path)
            .map(|_| ())
    };
    match acquired {
        Ok(()) => {}
        Err(_) => {
            // The lockfile doubles as a swept-at stamp: fresh
            // (<60s) means a peer just swept — skip. Older means
            // either stale (winner killed mid-sweep) or due for
            // the next 60s pass: steal it once and retry.
            let stale = std::fs::metadata(&lock_path)
                .and_then(|m| m.modified())
                .map(|t| t.elapsed().map(|d| d.as_secs() > 60).unwrap_or(false))
                .unwrap_or(false);
            if !stale {
                return; // another live process is sweeping
            }
            let _ = std::fs::remove_file(&lock_path);
            if std::fs::OpenOptions::new()
                .create_new(true)
                .write(true)
                .open(&lock_path)
                .is_err()
            {
                return;
            }
        }
    }
    let own_pid = std::process::id() as i32;
    if let Ok(entries) = std::fs::read_dir(&base) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            let Some(pid) = stale_pid_of(name) else {
                continue;
            };
            if pid == own_pid || pid_alive(pid) {
                continue;
            }
            let path = entry.path();
            // Never follow a planted symlink with remove_dir_all:
            // the link itself is the litter, its target may not be.
            let is_symlink = entry.file_type().map(|t| t.is_symlink()).unwrap_or(false);
            if is_symlink || !path.is_dir() {
                let _ = std::fs::remove_file(&path);
            } else {
                let _ = std::fs::remove_dir_all(&path);
            }
        }
    }
    // Lockfile intentionally left in place as the swept-at
    // stamp (see the freshness check above); the next sweep
    // steals it once it is >60s old.
}

/// Pid encoded in a `caduceus-test-*` name, when the trailing
/// `…-<pid>-<counter>` (or `…-<pid>.lock` for sweep lockfiles)
/// segments are numeric. `None` for any other shape.
fn stale_pid_of(name: &str) -> Option<i32> {
    // Strict namespace: sweep only entries this helper could have
    // created. A name without the prefix is never ours to remove,
    // whatever its trailing numeric segments look like (gen-1).
    let stem = name.strip_prefix("caduceus-test-")?;
    // Sweep lockfiles: `sweep-<pid>.lock` exactly (single numeric
    // segment). A label that merely starts with `sweep-` but ends
    // in a counter is a normal tempdir and falls through to the
    // generic parse below.
    if let Some(lock_stem) = stem.strip_prefix("sweep-") {
        if let Some(pid_text) = lock_stem.strip_suffix(".lock") {
            if !pid_text.is_empty() && pid_text.chars().all(|c| c.is_ascii_digit()) {
                return pid_text.parse().ok();
            }
        }
    }
    let mut parts = stem.rsplit('-');
    let _counter: u32 = parts.next()?.parse().ok()?;
    parts.next()?.parse().ok()
}

fn pid_alive(pid: i32) -> bool {
    if pid <= 0 {
        return false;
    }
    // SAFETY: `kill` with signal 0 is a pure liveness probe; it
    // delivers no signal. ESRCH ⇒ no such process (includes pids
    // beyond pid_max); EPERM ⇒ exists but owned by another user.
    let rc = unsafe { libc::kill(pid, 0) };
    if rc == 0 {
        return true;
    }
    std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
}

/// Unique scratch directory under `std::env::temp_dir()`.
///
/// Uniqueness derives from `std::process::id()` + a process-wide
/// monotonic `AtomicU64` counter — NEVER from the wall clock. The
/// macOS runner clock is coarse (~1 us) so two parallel tests can
/// observe the same nanosecond and collide; the pid + counter pair
/// is collision-free within a process and across parallel test
/// binaries (different pids).
///
/// Cleanup (#752): the dir is registered for removal at process
/// exit (atexit drain) and stale dead-pid dirs are swept on first
/// use — no call-site changes needed vs the historical no-cleanup
/// shape.
pub fn tempdir(label: &str) -> PathBuf {
    ensure_cleanup_registered();
    let n = COUNTER.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!(
        "caduceus-test-{label}-{}-{}",
        std::process::id(),
        n
    ));
    std::fs::create_dir_all(&dir).expect("create tempdir");
    lock_registry().push(dir.clone());
    dir
}

/// `tempfile::TempDir` with auto-cleanup, for the one site that
/// previously returned `TempDir` (tests/state/migration_test.rs).
/// Uniqueness same as `tempdir(label)`; the `TempDir` owns the
/// directory and removes it on drop. The parent (created via
/// `tempdir`) is registered for exit cleanup like every
/// `tempdir` dir (#752), so the empty parent does not linger.
pub fn tempdir_owned(label: &str) -> tempfile::TempDir {
    let parent = tempdir(label);
    tempfile::TempDir::new_in(parent).expect("TempDir new_in")
}
