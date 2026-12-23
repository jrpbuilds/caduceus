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
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use serde::{Deserialize, Serialize};

use crate::infra::error::CaduceusResult;
use crate::repo::fork_quarantine::{FORK_QUARANTINE_DIRNAME, REMOVED_DIRNAME};
use crate::review::engine::capture::CAPTURE_DIR_NAME;
use crate::state::oci_run::OciRunState;

/// What one retention sweep removed, in files and bytes, plus
/// any byte-ceiling overage the freshness/liveness guards kept.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SweepOutcome {
    /// Files (or directories) removed.
    pub pruned_files: u64,
    /// Bytes freed by the removals.
    pub pruned_bytes: u64,
    /// Bytes still above the class ceiling after the sweep
    /// because guarded files (inside the freshness floor, or
    /// with a live lifecycle row) were not deletable. Zero when
    /// the ceiling is met, disabled (`0`), or no ceiling ran.
    pub ceiling_unmet_bytes: u64,
}

impl SweepOutcome {
    /// True when nothing was pruned and no ceiling is unmet.
    pub fn is_blank(&self) -> bool {
        self.pruned_files == 0 && self.ceiling_unmet_bytes == 0
    }
}

/// One artefact class's on-disk footprint, as reported by
/// `doctor` (and passed through `status`). `class` is a stable
/// snake_case label; `bytes` sums only the regular files the
/// retention sweeps govern for that class.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct StateClassUsage {
    pub class: String,
    pub bytes: u64,
}

fn is_backup_name(name: &str) -> bool {
    name.starts_with("state.json.bak-")
        || name.starts_with("state.json.corrupt-")
        || name.starts_with("state.db.corrupt-")
        || name.starts_with("state_meta.json.corrupt-")
}

fn is_run_artifact_name(name: &str) -> bool {
    name.ends_with(".log")
        || name.ends_with(".result.json")
        || name.ends_with(".heartbeat")
        || name.ends_with(".preview.json")
        || name.ends_with(".dry-run.md")
}

fn is_capture_name(name: &str) -> bool {
    name.starts_with("run-") && name.ends_with(".json")
}

/// One governed file with the metadata the sweep decisions need.
struct ClassFile {
    path: PathBuf,
    modified: SystemTime,
    len: u64,
}

/// Collect regular files (no symlink follow) in `dir` whose
/// names satisfy `keep`, oldest first. Unstatable entries are
/// skipped, matching the sweeps' conservative posture.
fn collect_files(dir: &Path, keep: impl Fn(&str) -> bool) -> Vec<ClassFile> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut files = Vec::new();
    for entry in entries.flatten() {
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
        if !keep(name) {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        let Ok(modified) = meta.modified() else {
            continue;
        };
        files.push(ClassFile {
            path,
            modified,
            len: meta.len(),
        });
    }
    files.sort_by(|a, b| {
        a.modified
            .cmp(&b.modified)
            .then_with(|| a.path.cmp(&b.path))
    });
    files
}

/// Age-prune then ceiling-prune one file class, oldest first.
///
/// The age leg deletes files older than `cutoff` (skipped
/// entirely when `cutoff` is `None`: a retention window
/// reaching past the epoch prunes nothing by age, but the
/// byte ceiling still applies); the ceiling leg (active when
/// `ceiling_bytes > 0`) then deletes the oldest remaining
/// files until the class total is at or under the ceiling.
/// Nothing with `modified >= fresh_floor` is ever deleted by
/// either leg, and any overage that remains because of the
/// floor lands in `outcome.ceiling_unmet_bytes`.
fn sweep_file_leg(
    files: Vec<ClassFile>,
    cutoff: Option<SystemTime>,
    fresh_floor: SystemTime,
    ceiling_bytes: u64,
    outcome: &mut SweepOutcome,
) {
    let mut total: u64 = files.iter().map(|f| f.len).sum();
    let mut removed = vec![false; files.len()];

    for (i, file) in files.iter().enumerate() {
        if file.modified < fresh_floor
            && cutoff.is_some_and(|cutoff| file.modified < cutoff)
            && fs::remove_file(&file.path).is_ok()
        {
            removed[i] = true;
            total = total.saturating_sub(file.len);
            outcome.pruned_files += 1;
            outcome.pruned_bytes += file.len;
        }
    }

    if ceiling_bytes > 0 {
        for (i, file) in files.iter().enumerate() {
            if total <= ceiling_bytes {
                break;
            }
            if removed[i] || file.modified >= fresh_floor {
                continue;
            }
            if fs::remove_file(&file.path).is_ok() {
                total = total.saturating_sub(file.len);
                outcome.pruned_files += 1;
                outcome.pruned_bytes += file.len;
            }
        }
        outcome.ceiling_unmet_bytes += total.saturating_sub(ceiling_bytes);
    }
}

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
/// Returns what was pruned (files and bytes; no byte ceiling
/// applies to this class).
pub fn prune_backups(state_dir: &Path, retention_days: u64) -> CaduceusResult<SweepOutcome> {
    // A window reaching back past the epoch (huge
    // `run_retention_days`) means nothing can be older than it:
    // prune nothing. `checked_sub` returns None there; the plain
    // `Sub` impl panics ("overflow when subtracting duration from
    // SystemTime", both profiles — verified rustc 1.97.1), which
    // would crash every tick.
    let Some(cutoff) = std::time::SystemTime::now().checked_sub(std::time::Duration::from_secs(
        retention_days.saturating_mul(86400),
    )) else {
        return Ok(SweepOutcome::default());
    };

    let mut outcome = SweepOutcome::default();

    let Ok(entries) = fs::read_dir(state_dir) else {
        return Ok(outcome);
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
        // arms, meta.rs quarantine). Operators' manual backups follow
        // the `state.db.backup-*` convention in docs/recovery.md and
        // must never match. Untimed markers and active files are never
        // touched.
        if !is_backup_name(name) {
            continue;
        }

        // Check file age.
        let Ok(meta) = fs::metadata(&path) else {
            continue;
        };
        let Ok(modified) = meta.modified() else {
            continue;
        };

        if modified < cutoff && fs::remove_file(&path).is_ok() {
            outcome.pruned_files += 1;
            outcome.pruned_bytes += meta.len();
        }
    }

    Ok(outcome)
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
/// Returns what was pruned across both legs, age window only
/// (no byte ceilings). A missing `runs/` or `capture/`
/// directory skips that leg; a blank outcome means nothing was
/// pruned.
pub fn prune_run_artifacts(state_dir: &Path, retention_days: u64) -> CaduceusResult<SweepOutcome> {
    prune_run_artifacts_with_ceilings(state_dir, retention_days, 0, 0)
}

/// [`prune_run_artifacts`] with per-leg byte ceilings: after
/// the age leg, each class is pruned oldest-first until its
/// total is at or under its ceiling (`0` disables that leg's
/// ceiling). The 1-hour freshness floor applies to both legs
/// and always wins over the ceiling; see [`sweep_file_leg`].
pub fn prune_run_artifacts_with_ceilings(
    state_dir: &Path,
    retention_days: u64,
    run_artifact_bytes_ceiling: u64,
    capture_bytes_ceiling: u64,
) -> CaduceusResult<SweepOutcome> {
    let now = std::time::SystemTime::now();
    // Same huge-window rule as `prune_backups`: a window reaching
    // back past the epoch means nothing can be older than it, so
    // the age leg is skipped (`None` cutoff) — but only the age
    // leg: the byte ceilings below still apply.
    let cutoff = now.checked_sub(std::time::Duration::from_secs(
        retention_days.saturating_mul(86400),
    ));
    // Heartbeat-freshness floor mirroring `worktree/gc.rs` (1h):
    // files modified within the last hour are never eligible,
    // regardless of the retention window. `checked_sub` again so
    // a broken pre-epoch clock prunes nothing instead of
    // panicking.
    let Some(fresh_floor) = now.checked_sub(std::time::Duration::from_secs(3600)) else {
        return Ok(SweepOutcome::default());
    };

    // `collect_files` stats the link itself (no follow): a
    // symlinked artifact is never removed, matching the status
    // reader's symlink rejection. Directories are skipped the
    // same way.
    let mut outcome = SweepOutcome::default();
    sweep_file_leg(
        collect_files(&state_dir.join("runs"), is_run_artifact_name),
        cutoff,
        fresh_floor,
        run_artifact_bytes_ceiling,
        &mut outcome,
    );

    // Capture records (2.1 Step F): same window, freshness
    // floor, and regular-file rule as the runs leg.
    sweep_file_leg(
        collect_files(&state_dir.join(CAPTURE_DIR_NAME), is_capture_name),
        cutoff,
        fresh_floor,
        capture_bytes_ceiling,
        &mut outcome,
    );

    Ok(outcome)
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
/// Returns what was pruned, age window only (no byte ceiling).
/// A blank outcome happens when the `oci-runs/` directory is
/// missing, or when the retention window reaches back past the
/// epoch.
pub fn prune_oci_run_dirs(
    state_dir: &Path,
    retention_days: u64,
    runs: &dyn OciRunState,
) -> CaduceusResult<SweepOutcome> {
    prune_oci_run_dirs_with_ceiling(state_dir, retention_days, runs, 0)
}

/// [`prune_oci_run_dirs`] with a byte ceiling over the whole
/// `oci-runs/` tree: after the age leg, remaining deletable
/// dirs (past the freshness floor, terminal or row-less) are
/// removed oldest-newest-mtime first until the total is at or
/// under the ceiling (`0` disables). Fresh and non-terminal
/// dirs count toward the total but are never deleted; any
/// remainder lands in `ceiling_unmet_bytes`.
pub fn prune_oci_run_dirs_with_ceiling(
    state_dir: &Path,
    retention_days: u64,
    runs: &dyn OciRunState,
    oci_run_bytes_ceiling: u64,
) -> CaduceusResult<SweepOutcome> {
    let now = SystemTime::now();
    // Same huge-window rule as the sibling sweeps: a window
    // reaching back past the epoch means nothing can be older
    // than it, so the age leg is skipped (`None` cutoff) — but
    // only the age leg: the byte ceiling below still applies.
    let cutoff = now.checked_sub(std::time::Duration::from_secs(
        retention_days.saturating_mul(86400),
    ));
    let Some(fresh_floor) = now.checked_sub(std::time::Duration::from_secs(3600)) else {
        return Ok(SweepOutcome::default());
    };

    let oci_runs_dir = state_dir.join("oci-runs");
    let Ok(entries) = fs::read_dir(&oci_runs_dir) else {
        return Ok(SweepOutcome::default());
    };

    // Collect every run dir with its subtree stats first so the
    // ceiling leg sees the same total the doctor reports.
    struct ClassDir {
        path: PathBuf,
        newest: SystemTime,
        bytes: u64,
        deletable: bool,
    }
    let mut dirs: Vec<ClassDir> = Vec::new();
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
        let Some((newest, bytes)) = tree_stats(&path) else {
            continue;
        };

        // Non-terminal-row guard: a dir whose run id still has
        // an active or unresolved lifecycle row is never
        // deletable. A store read failure is conservative the
        // same way.
        let deletable = match runs.get(run_id) {
            Ok(Some(row)) => row.state.is_terminal(),
            Ok(_) => true,
            Err(_) => false,
        };

        dirs.push(ClassDir {
            path,
            newest,
            bytes,
            deletable,
        });
    }
    dirs.sort_by(|a, b| a.newest.cmp(&b.newest).then_with(|| a.path.cmp(&b.path)));

    let mut outcome = SweepOutcome::default();
    let mut total: u64 = dirs.iter().map(|d| d.bytes).sum();
    let mut removed = vec![false; dirs.len()];

    for (i, dir) in dirs.iter().enumerate() {
        if dir.deletable
            && dir.newest < fresh_floor
            && cutoff.is_some_and(|cutoff| dir.newest < cutoff)
            && fs::remove_dir_all(&dir.path).is_ok()
        {
            removed[i] = true;
            total = total.saturating_sub(dir.bytes);
            outcome.pruned_files += 1;
            outcome.pruned_bytes += dir.bytes;
        }
    }

    if oci_run_bytes_ceiling > 0 {
        for (i, dir) in dirs.iter().enumerate() {
            if total <= oci_run_bytes_ceiling {
                break;
            }
            if removed[i] || !dir.deletable || dir.newest >= fresh_floor {
                continue;
            }
            if fs::remove_dir_all(&dir.path).is_ok() {
                total = total.saturating_sub(dir.bytes);
                outcome.pruned_files += 1;
                outcome.pruned_bytes += dir.bytes;
            }
        }
        outcome.ceiling_unmet_bytes += total.saturating_sub(oci_run_bytes_ceiling);
    }

    Ok(outcome)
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
/// Returns what was pruned (files and bytes). Blank when the
/// `.removed/` directory is missing or the retention window
/// reaches back past the epoch.
pub fn prune_quarantine_markers(
    state_dir: &Path,
    retention_days: u64,
) -> CaduceusResult<SweepOutcome> {
    // Same huge-window rule as the sibling sweeps.
    let Some(cutoff) = SystemTime::now().checked_sub(std::time::Duration::from_secs(
        retention_days.saturating_mul(86400),
    )) else {
        return Ok(SweepOutcome::default());
    };

    let removed_dir = state_dir
        .join(FORK_QUARANTINE_DIRNAME)
        .join(REMOVED_DIRNAME);
    let Ok(entries) = fs::read_dir(&removed_dir) else {
        return Ok(SweepOutcome::default());
    };

    let mut outcome = SweepOutcome::default();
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
            outcome.pruned_files += 1;
            outcome.pruned_bytes += meta.len();
        }
    }

    Ok(outcome)
}

/// Walk `root` (inclusive) and return `(newest mtime, total
/// regular-file bytes)` for the subtree.
///
/// Uses `symlink_metadata` so symlinks are not followed (and
/// contribute no bytes). Any unreadable entry causes `None`
/// (caller treats that as fresh and skips the run dir).
fn tree_stats(root: &Path) -> Option<(SystemTime, u64)> {
    let mut newest: Option<SystemTime> = None;
    let mut bytes: u64 = 0;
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
        } else if meta.is_file() {
            bytes = bytes.saturating_add(meta.len());
        }
    }

    newest.map(|newest| (newest, bytes))
}

/// Per-class on-disk bytes for the classes the retention
/// sweeps govern, in a stable order: run artifacts, captures,
/// OCI run dirs, attic archives, and timestamped state backups.
/// Runs, captures, and backups count only files matching the
/// same predicates the sweeps prune (operator drops and
/// foreign files are excluded, exactly as the sweeps exclude
/// them). The attic directory is fully daemon-governed, so
/// every regular file under it counts as attic usage, matching
/// the attic sweep. Unreadable subtrees contribute nothing
/// rather than failing the report.
pub fn disk_class_usage(state_dir: &Path) -> Vec<StateClassUsage> {
    let sum_files = |files: Vec<ClassFile>| StateClassUsage {
        class: String::new(),
        bytes: files.iter().map(|f| f.len).sum(),
    };
    let mut usage = Vec::with_capacity(5);

    let mut runs = sum_files(collect_files(&state_dir.join("runs"), is_run_artifact_name));
    runs.class = "run_artifacts".to_string();
    usage.push(runs);

    let mut captures = sum_files(collect_files(
        &state_dir.join(CAPTURE_DIR_NAME),
        is_capture_name,
    ));
    captures.class = "captures".to_string();
    usage.push(captures);

    let mut oci_bytes = 0u64;
    if let Ok(entries) = fs::read_dir(state_dir.join("oci-runs")) {
        for entry in entries.flatten() {
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if !file_type.is_dir() {
                continue;
            }
            if let Some((_, bytes)) = tree_stats(&entry.path()) {
                oci_bytes = oci_bytes.saturating_add(bytes);
            }
        }
    }
    usage.push(StateClassUsage {
        class: "oci_runs".to_string(),
        bytes: oci_bytes,
    });

    let mut attic = sum_files(collect_files(&state_dir.join("attic"), |_| true));
    attic.class = "attic".to_string();
    usage.push(attic);

    // Backups use the prune_backups predicate, counted with
    // followed metadata like the sweep, so the total matches
    // what a sweep would observe.
    let mut backup_bytes = 0u64;
    if let Ok(entries) = fs::read_dir(state_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if is_backup_name(name) {
                if let Ok(meta) = fs::metadata(&path) {
                    backup_bytes = backup_bytes.saturating_add(meta.len());
                }
            }
        }
    }
    usage.push(StateClassUsage {
        class: "backups".to_string(),
        bytes: backup_bytes,
    });

    usage
}
