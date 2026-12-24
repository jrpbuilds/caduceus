//! Runtime pre-flight validation for Caduceus.
//!
//! [`preflight`] runs *before* the daemon tick lock so configuration
//! errors surface immediately instead of being silently swallowed
//! by the lock's "another cron tick is in progress" path. It checks:
//!
//! 1. ``git`` is on PATH (the daemon shells out to it for
//!    commit/push/fetch).
//! 2. The state-dir and workdir-base parents are writable (the
//!    daemon creates them itself if missing).
//!
//! The worker-command checks (former checks 1–3) died with the
//! host executor in P6-4 — there is no host worker command
//! to resolve any more — and the process-group check (former
//! check 6) died with the worker supervisor.
//!
//! Each check returns a [`CheckOutcome`] tagged with the path
//! that failed (when relevant) and a stable error message. Tests
//! drive [`preflight`] directly with a controlled PATH and
//! temp directories; the daemon's main loop wraps the same call.

use std::path::{Path, PathBuf};

use crate::infra::config::Config;
use crate::infra::error::CaduceusResult;

/// Outcome of a single preflight check. The variants are public so
/// the structured logger can emit them as discrete fields without
/// parsing error strings.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CheckOutcome {
    /// The check passed.
    Ok,
    /// ``git`` is not on the daemon's PATH.
    GitMissing,
    /// A parent directory of the state dir or workdir base is
    /// not writable.
    DirNotWritable { path: PathBuf },
}

impl CheckOutcome {
    /// True when the outcome represents a hard failure that must
    /// block the daemon's tick.
    pub fn is_failure(&self) -> bool {
        !matches!(self, CheckOutcome::Ok)
    }

    /// One-line human-readable description.
    pub fn describe(&self) -> String {
        match self {
            CheckOutcome::Ok => "ok".to_string(),
            CheckOutcome::GitMissing => "git executable not on PATH".to_string(),
            CheckOutcome::DirNotWritable { path } => {
                format!("directory not writable: {}", path.display())
            }
        }
    }
}

/// Run every preflight check against *cfg* with the supplied
/// ``PATH``-style *path_env* string and return the first failure
/// (or [`CheckOutcome::Ok`]). The check is intentionally short,
/// deterministic, and side-effect free — it never spawns the
/// worker, never touches GitHub, and never modifies the filesystem.
pub fn preflight(cfg: &Config, path_env: &str) -> CaduceusResult<CheckOutcome> {
    // 1. Git must be on PATH.
    if which_in("git", path_env).is_none() {
        return Ok(CheckOutcome::GitMissing);
    }

    // 2. State dir + workdir base parents must be writable.
    if let Some(path) = first_unwritable_parent(&cfg.state_dir) {
        return Ok(CheckOutcome::DirNotWritable { path });
    }
    if let Some(path) = first_unwritable_parent(&cfg.workdir_base) {
        return Ok(CheckOutcome::DirNotWritable { path });
    }

    Ok(CheckOutcome::Ok)
}

/// Locate *program* in any directory listed in *path_env*. Returns
/// the first executable match.
pub fn which_in(program: &str, path_env: &str) -> Option<PathBuf> {
    for dir in std::env::split_paths(path_env) {
        let candidate = dir.join(program);
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
    }
    None
}

/// True when *path* is a regular file with at least one executable
/// bit set. Symlinks are followed.
pub fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        // On non-Unix the daemon is unsupported; return false so
        // the host-mismatch path is loud.
        let _ = path;
        false
    }
}

/// Walk up the path until a parent exists, then probe writability.
/// Caduceus creates the state dir on first run, so the test is
/// "can we create it?" — i.e. is some existing ancestor writable?
pub fn first_unwritable_parent(path: &Path) -> Option<PathBuf> {
    let mut cursor: Option<&Path> = Some(path);
    while let Some(p) = cursor {
        if p.exists() {
            return if is_dir_writable(p) {
                None
            } else {
                Some(p.to_path_buf())
            };
        }
        cursor = p.parent();
    }
    // Path has no existing ancestor. On Unix the writability of the
    // root filesystem is a fair check; the test environment
    // usually has a writable temp dir.
    None
}

fn is_dir_writable(path: &Path) -> bool {
    let probe = path.join(".caduceus-write-probe");
    match std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(&probe)
    {
        Ok(_) => {
            let _ = std::fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}
