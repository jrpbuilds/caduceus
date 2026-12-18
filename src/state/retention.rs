//! Backup retention and state compaction.
//!
//! Prune old backup and corruption-archive files from the state
//! directory, keeping only files within the configured retention
//! window plus active state, claims, checkpoints, and corruption
//! evidence. Also prunes finished-run artifacts (transcripts,
//! archived results, dry-run previews, stale heartbeats) from
//! `<state_dir>/runs/`, terminal OCI run directories from
//! `<state_dir>/oci-runs/`, and fork-quarantine forensic
//! removal markers. The `runs/` and `oci-runs/` legs carry a
//! freshness guard that mirrors the worktree-GC liveness rule
//! so in-flight runs are never touched; markers are
//! write-once and age out on the cutoff alone.

use std::fs;
use std::path::Path;
use std::time::SystemTime;

use crate::infra::error::CaduceusResult;
use crate::repo::fork_quarantine::{FORK_QUARANTINE_DIRNAME, REMOVED_DIRNAME};
use crate::review::engine::capture::CAPTURE_DIR_NAME;
use crate::state::oci_run::OciRunState;

/// Prune backup and corruption-archive files older than
/// `retention_days`. Preserves:
///
/// - Active queue state (`state.json`, `state.db`)
/// - Active metadata (`state_meta.json`)
/// - Active claims (`claims/`)
/// - Active checkpoints (`checkpoints/`)
/// - Corruption evidence markers (`*.corrupt` without timestamp)
///
/// Eligible for pruning:
///
/// - Timestamped backups (`state.json.bak-<ts>`)
/// - Timestamped corruption archives (`state.json.corrupt-<ts>`,
///   `state.db.corrupt-<ts>`, `state_meta.json.corrupt-<ts>`)
///
/// Returns the number of pruned files.
pub fn prune_backups(state_dir: &Path, retention_days: u64) -> CaduceusResult<u64> {
    // A window reaching back past the epoch (huge
    // `run_retention_days`) means nothing can be older than it:
    // prune nothing. `checked_sub` returns None there; the plain
    // `Sub` impl panics ("overflow when subtracting duration from
    // SystemTime", both profiles — verified rustc 1.97.1), which
    // would crash every tick.
    let Some(cutoff) = std::time::SystemTime::now().checked_sub(std::time::Duration::from_secs(
        retention_days.saturating_mul(86400),
    )) else {
        return Ok(0);
    };

    let mut pruned = 0u64;

    let Ok(entries) = fs::read_dir(state_dir) else {
        return Ok(0);
    };

    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };

        // Only prune timestamped backup/archive files. The classes
        // match the daemon's own writers (migrate.rs install/recover
        // arms, meta.rs quarantine). Operators' manual backups
        // follow the wiki's `state.db.backup-*` convention and must
        // never match. Untimed markers and active files are never
        // touched.
        let is_backup = name.starts_with("state.json.bak-")
            || name.starts_with("state.json.corrupt-")
            || name.starts_with("state.db.corrupt-")
            || name.starts_with("state_meta.json.corrupt-");

        if !is_backup {
            continue;
        }

        // Check file age.
        let Ok(meta) = fs::metadata(&path) else {
            continue;
        };
        let Ok(modified) = meta.modified() else {
            continue;
        };

        if modified < cutoff {
            let _ = fs::remove_file(&path);
            pruned += 1;
        }
    }

    Ok(pruned)
}

/// Prune finished-run artifacts from `<state_dir>/runs/` older
/// than `retention_days`. Eligible classes, by
/// suffix — the run-id prefix is an opaque ULID:
///
/// - Worker transcripts (`<run_id>.log`)
/// - Archived results (`<run_id>.result.json`)
/// - Dry-run previews (`<run_id>.preview.json`,
///   `<run_id>.dry-run.md`)
/// - Heartbeats (`<run_id>.heartbeat`) — only stale ones; see
///   the freshness guard below.
///
/// Safety (mirrors the `worktree/gc.rs` liveness rule): a live
/// run's supervisor rewrites its heartbeat at most once per
/// second and appends to its transcript continuously, so both
/// always carry a fresh mtime. Any file whose mtime is within
/// the last hour is skipped unconditionally — the sweep can
/// never delete an in-flight run's heartbeat and make the
/// worktree GC reap a live worktree (the bug class). A
/// heartbeat older than the cutoff is already inert for GC
/// (it skips stale heartbeats), so pruning it changes no GC
/// decision.
///
/// Preserves: anything not matching the five suffixes (operator
/// drops, foreign files), directories, symlinks, and atomic-write
/// temporaries (they end in `.tmp.<pid>.<nanos>`, never in a
/// matched suffix).
///
/// Returns the number of pruned files across both legs. A
/// missing `runs/` or `capture/` directory skips that leg;
/// `Ok(0)` only when nothing was pruned.
pub fn prune_run_artifacts(state_dir: &Path, retention_days: u64) -> CaduceusResult<u64> {
    let now = std::time::SystemTime::now();
    // Same huge-window rule as `prune_backups`: a window reaching
    // back past the epoch means nothing can be older than it —
    // prune nothing rather than panicking.
    let Some(cutoff) = now.checked_sub(std::time::Duration::from_secs(
        retention_days.saturating_mul(86400),
    )) else {
        return Ok(0);
    };
    // Heartbeat-freshness floor mirroring `worktree/gc.rs` (1h):
    // files modified within the last hour are never eligible,
    // regardless of the retention window. `checked_sub` again so
    // a broken pre-epoch clock prunes nothing instead of
    // panicking.
    let Some(fresh_floor) = now.checked_sub(std::time::Duration::from_secs(3600)) else {
        return Ok(0);
    };

    let mut pruned = 0u64;

    let runs_dir = state_dir.join("runs");
    let entries = fs::read_dir(&runs_dir)
        .map(|d| d.flatten().collect::<Vec<_>>())
        .unwrap_or_default();
    for entry in entries {
        let path = entry.path();
        // `entry.file_type()` stats the link itself (no follow):
        // a symlinked artifact is never removed, matching the
        // status reader's symlink rejection. Directories are
        // skipped the same way.
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if !file_type.is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };

        let is_run_artifact = name.ends_with(".log")
            || name.ends_with(".result.json")
            || name.ends_with(".heartbeat")
            || name.ends_with(".preview.json")
            || name.ends_with(".dry-run.md");

        if !is_run_artifact {
            continue;
        }

        // Check file age.
        let Ok(meta) = fs::metadata(&path) else {
            continue;
        };
        let Ok(modified) = meta.modified() else {
            continue;
        };

        // In-flight guard: never touch anything a live run may
        // still be writing, regardless of the window.
        if modified >= fresh_floor {
            continue;
        }

        if modified < cutoff {
            let _ = fs::remove_file(&path);
            pruned += 1;
        }
    }

    // Capture records (2.1 Step F): same window and
    // freshness floor, regular `run-<ulid>.json` files only —
    // symlinks and directories are never followed or removed.
    let capture_dir = state_dir.join(CAPTURE_DIR_NAME);
    if let Ok(entries) = fs::read_dir(&capture_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if !file_type.is_file() {
                continue;
            }
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if !name.starts_with("run-") || !name.ends_with(".json") {
                continue;
            }
            let Ok(meta) = fs::metadata(&path) else {
                continue;
            };
            let Ok(modified) = meta.modified() else {
                continue;
            };
            if modified >= fresh_floor {
                continue;
            }
            if modified < cutoff {
                let _ = fs::remove_file(&path);
                pruned += 1;
            }
        }
    }

    Ok(pruned)
}

/// Prune terminal-run directories from `<state_dir>/oci-runs/`
/// older than `retention_days`.
///
/// Each entry under `oci-runs/` is a per-dispatch throwaway
/// directory (`<run_id>/` containing `output/`, `git-shadow`,
/// `engine.log`, `provenance.log`). Eligible for pruning when:
///
/// - The entry is a real directory (files and symlinks are skipped).
/// - The newest mtime in the directory subtree is older than the
///   1-hour freshness floor (same guard as `prune_run_artifacts`):
///   a live container appends `engine.log` continuously without
///   necessarily refreshing the directory's own mtime, so a
///   dir-only check would incorrectly delete an in-flight run.
/// - That newest mtime is also older than the retention cutoff.
/// - There is no non-terminal row in `oci_runs` for the run id
///   (defense in depth; today terminal status updates the row to
///   `Removed`, but the sweep must not rely on ordering relative
///   to every lifecycle transition). Missing rows are treated as
///   deletable — pre-container abort debris never minted a row.
///
/// Returns the number of pruned directories. `Ok(0)` when the
/// `oci-runs/` directory is missing, or when the retention window
/// reaches back past the epoch.
pub fn prune_oci_run_dirs(
    state_dir: &Path,
    retention_days: u64,
    runs: &dyn OciRunState,
) -> CaduceusResult<u64> {
    let now = SystemTime::now();
    // Same huge-window rule as the sibling sweeps: a window
    // reaching back past the epoch means nothing can be older
    // than it — prune nothing rather than panicking.
    let Some(cutoff) = now.checked_sub(std::time::Duration::from_secs(
        retention_days.saturating_mul(86400),
    )) else {
        return Ok(0);
    };
    let Some(fresh_floor) = now.checked_sub(std::time::Duration::from_secs(3600)) else {
        return Ok(0);
    };

    let oci_runs_dir = state_dir.join("oci-runs");
    let Ok(entries) = fs::read_dir(&oci_runs_dir) else {
        return Ok(0);
    };

    let mut pruned = 0u64;

    for entry in entries.flatten() {
        let path = entry.path();
        // `entry.file_type()` stats the link itself (no follow):
        // a symlink posing as a run dir is never removed.
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if !file_type.is_dir() {
            continue;
        }
        let Some(run_id) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };

        // Effective mtime is the newest mtime of the directory
        // and its subtree. An unreadable entry is treated as
        // fresh (conservative skip) so a permission glitch cannot
        // delete an in-flight run.
        let Some(modified) = newest_mtime_in_tree(&path) else {
            continue;
        };

        if modified >= fresh_floor {
            continue;
        }

        if modified >= cutoff {
            continue;
        }

        // Non-terminal-row guard: skip any dir whose run id still
        // has an active or unresolved lifecycle row.
        match runs.get(run_id) {
            Ok(Some(row)) if !row.state.is_terminal() => continue,
            Ok(_) => {}
            // A store read failure is conservative: skip this
            // entry rather than risk deleting an in-flight dir.
            Err(_) => continue,
        }

        if fs::remove_dir_all(&path).is_ok() {
            pruned += 1;
        }
    }

    Ok(pruned)
}

/// Prune fork-quarantine forensic removal markers
/// (`<state_dir>/fork-quarantine/.removed/<ts>-<leaf>.removed`)
/// older than `retention_days`.
///
/// One marker is written per quarantine-clone removal, and the
/// quarantine orphan sweep deliberately skips the `.removed/`
/// directory — without this sweep the markers accumulate
/// forever. Markers are write-once and never updated after
/// the clone they record is gone, so (unlike run artifacts,
/// which a live supervisor keeps refreshing) no freshness
/// floor is needed: a marker younger than the window always
/// survives on age alone.
///
/// Preserves: the quarantine clones themselves (owned by the
/// quarantine orphan sweep), directories and symlinks, and
/// any file not ending in `.removed` (operator drops).
///
/// Returns the number of pruned markers. `Ok(0)` when the
/// `.removed/` directory is missing or the retention window
/// reaches back past the epoch.
pub fn prune_quarantine_markers(state_dir: &Path, retention_days: u64) -> CaduceusResult<u64> {
    // Same huge-window rule as the sibling sweeps.
    let Some(cutoff) = SystemTime::now().checked_sub(std::time::Duration::from_secs(
        retention_days.saturating_mul(86400),
    )) else {
        return Ok(0);
    };

    let removed_dir = state_dir
        .join(FORK_QUARANTINE_DIRNAME)
        .join(REMOVED_DIRNAME);
    let Ok(entries) = fs::read_dir(&removed_dir) else {
        return Ok(0);
    };

    let mut pruned = 0u64;
    for entry in entries.flatten() {
        // `entry.file_type()` stats the link itself (no follow):
        // symlinks and directories are never removed.
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if !file_type.is_file() {
            continue;
        }
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !name.ends_with(".removed") {
            continue;
        }
        let Ok(meta) = fs::metadata(&path) else {
            continue;
        };
        let Ok(modified) = meta.modified() else {
            continue;
        };
        if modified < cutoff && fs::remove_file(&path).is_ok() {
            pruned += 1;
        }
    }

    Ok(pruned)
}

/// Walk `root` (inclusive) and return the newest mtime found.
///
/// Uses `symlink_metadata` so symlinks are not followed. Any
/// unreadable entry causes `None` (caller treats that as fresh
/// and skips the run dir).
fn newest_mtime_in_tree(root: &Path) -> Option<SystemTime> {
    let mut newest: Option<SystemTime> = None;
    let mut stack = vec![root.to_path_buf()];

    while let Some(path) = stack.pop() {
        let meta = fs::symlink_metadata(&path).ok()?;
        let modified = meta.modified().ok()?;
        newest = Some(match newest {
            Some(prev) if prev >= modified => prev,
            _ => modified,
        });

        if meta.is_dir() {
            let entries = fs::read_dir(&path).ok()?;
            for entry in entries {
                let entry = entry.ok()?;
                stack.push(entry.path());
            }
        }
    }

    newest
}
