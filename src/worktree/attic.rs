//! Attic for preserved failed-run worktrees.
//!
//! When `cfg.archive_on_retry` is enabled, the daemon archives the
//! working tree of a previous failed attempt before removing it.
//! The attic lives under `<state_dir>/attic`. A retention sweep runs
//! on every daemon pulse and removes archives older than
//! `cfg.attic_retention_days`.
//!
//! Archives are plain `.tar` files. The repository does not depend on
//! `zstd`, so compression is intentionally omitted per the
//! scope ("use plain `.tar` if `zstd` is not already a dependency").

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use chrono::{DateTime, Utc};

use crate::infra::config::Config;
use crate::infra::error::{CaduceusError, CaduceusResult};

/// Return the daemon's attic directory: `<state_dir>/attic`.
pub(crate) fn attic_dir(cfg: &Config) -> PathBuf {
    cfg.state_dir.join("attic")
}

/// Build an archive file name for a previous attempt of an issue.
fn archive_name(owner: &str, repo: &str, issue_number: u64, run_id: &str, now: u64) -> String {
    format!("{owner}-{repo}-{issue_number}-{run_id}-{now}.tar")
}

/// Archive a working tree to the attic.
///
/// The resulting file is named `<owner>-<repo>-<issue>-<run_id>-<unix_ts>.tar`
/// and lives under `<state_dir>/attic`. The source tree is captured
/// under a top-level directory named after its basename (the run id)
/// so extraction recreates the original layout.
pub async fn archive(
    cfg: &Config,
    owner: &str,
    repo: &str,
    issue_number: u64,
    run_id: &str,
    source: &Path,
) -> CaduceusResult<PathBuf> {
    let dir = attic_dir(cfg);
    fs::create_dir_all(&dir).map_err(|err| CaduceusError::Worktree {
        context: "attic-archive",
        stderr: format!("create attic dir {}: {err}", dir.display()),
    })?;

    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let name = archive_name(owner, repo, issue_number, run_id, now);
    let dest = dir.join(&name);

    let file = fs::File::create(&dest).map_err(|err| CaduceusError::Worktree {
        context: "attic-archive",
        stderr: format!("create archive {}: {err}", dest.display()),
    })?;

    let mut builder = tar::Builder::new(file);
    let basename = source
        .file_name()
        .unwrap_or_else(|| std::ffi::OsStr::new("worktree"));
    builder
        .append_dir_all(basename, source)
        .map_err(|err| CaduceusError::Worktree {
            context: "attic-archive",
            stderr: format!("archive {} -> {}: {err}", source.display(), dest.display()),
        })?;
    builder.finish().map_err(|err| CaduceusError::Worktree {
        context: "attic-archive",
        stderr: format!("finish archive {}: {err}", dest.display()),
    })?;

    Ok(dest)
}

/// Remove attic archives older than `cfg.attic_retention_days`,
/// then enforce `cfg.attic_bytes_ceiling` oldest-first.
///
/// Returns what was removed. Non-file entries are ignored.
/// Errors deleting individual archives are logged but do not abort
/// the sweep. The ceiling leg never touches archives modified
/// within the last hour (an archive build may still be writing
/// one); any overage that leaves behind is reported in
/// `ceiling_unmet_bytes`. A `0` ceiling disables the byte bound.
pub async fn sweep(cfg: &Config) -> CaduceusResult<crate::state::retention::SweepOutcome> {
    use crate::state::retention::SweepOutcome;

    let dir = attic_dir(cfg);
    let mut outcome = SweepOutcome::default();
    if !dir.is_dir() {
        return Ok(outcome);
    }

    let now = Utc::now();
    let cutoff = now - chrono::Duration::days(cfg.attic_retention_days as i64);
    let fresh_floor = now - chrono::Duration::hours(1);

    let entries = fs::read_dir(&dir).map_err(|err| CaduceusError::Worktree {
        context: "attic-sweep",
        stderr: format!("read attic dir {}: {err}", dir.display()),
    })?;

    struct Archive {
        path: PathBuf,
        mtime: DateTime<Utc>,
        len: u64,
    }
    let mut archives: Vec<Archive> = Vec::new();
    for entry in entries.flatten() {
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let Some(modified) = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        else {
            continue;
        };
        let mtime =
            DateTime::<Utc>::from_timestamp(modified.as_secs() as i64, 0).unwrap_or_else(|| now);
        archives.push(Archive {
            path: entry.path(),
            mtime,
            len: meta.len(),
        });
    }
    archives.sort_by(|a, b| a.mtime.cmp(&b.mtime).then_with(|| a.path.cmp(&b.path)));

    let mut total: u64 = archives.iter().map(|a| a.len).sum();
    let mut removed = vec![false; archives.len()];

    for (i, archive) in archives.iter().enumerate() {
        if archive.mtime < cutoff {
            match fs::remove_file(&archive.path) {
                Ok(()) => {
                    removed[i] = true;
                    total = total.saturating_sub(archive.len);
                    outcome.pruned_files += 1;
                    outcome.pruned_bytes += archive.len;
                    tracing::info!(path = %archive.path.display(), "removed stale attic archive");
                }
                Err(err) => {
                    tracing::warn!(path = %archive.path.display(), error = %err, "failed to remove stale attic archive");
                }
            }
        }
    }

    let ceiling = cfg.attic_bytes_ceiling;
    if ceiling > 0 {
        for (i, archive) in archives.iter().enumerate() {
            if total <= ceiling {
                break;
            }
            if removed[i] || archive.mtime >= fresh_floor {
                continue;
            }
            if fs::remove_file(&archive.path).is_ok() {
                total = total.saturating_sub(archive.len);
                outcome.pruned_files += 1;
                outcome.pruned_bytes += archive.len;
                tracing::info!(path = %archive.path.display(), "removed attic archive over byte ceiling");
            }
        }
        outcome.ceiling_unmet_bytes += total.saturating_sub(ceiling);
    }

    Ok(outcome)
}
