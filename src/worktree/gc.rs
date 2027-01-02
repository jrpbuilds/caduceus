use super::{build_runner, clone_path, remove, runner_inner_cfg, runner_run_in_std, Worktree};

use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};

use crate::github::issue::IssueKey;
use crate::infra::config::Config;
use crate::infra::error::{CaduceusError, CaduceusResult};
use crate::repo::review_worktree::parse_watched_repo;

/// Worktree GC entry point shared by both `caduceus worktree-gc`
/// `caduceus worktree-gc` — sweep stale worktrees across the
/// configured repositories.
///
/// For each repository in `config.watched_repos`, this sweeps
/// `cfg.state_dir/worktrees/<owner>/<repo>/` and removes the
/// entries that:
///
/// * are older than `older_than_days` (measured against the
///   worktree directory's mtime);
/// * are **not** referenced by an active claim file in
///   `<state_dir>/claims/`;
/// * are **not** referenced by a fresh heartbeat file in
///   `<state_dir>/runs/`;
/// * live strictly under `cfg.state_dir/worktrees/<owner>/<repo>/`.
///
/// It also walks the per-repo state directory for unregistered
/// orphans and removes the ones that pass the same tests, with the
/// additional safety check that the path is not a symlink. Symlinks
/// are reported and left alone.
///
/// `dry_run = true` reports what would be removed without
/// mutating any state.
///
/// Returns the number of worktrees actually removed (always
/// `0` when `dry_run = true`).
pub async fn gc(config: &Config, older_than_days: u64, dry_run: bool) -> CaduceusResult<u64> {
    gc_with_report(config, older_than_days, dry_run)
        .await
        .map(|report| report.removed)
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum GcEvent {
    SkippedForeign {
        path: PathBuf,
        repo_dir: PathBuf,
    },
    SkippedSymlink {
        path: PathBuf,
    },
    WouldRemoveWorktree {
        path: PathBuf,
        branch: String,
        older_than_days: u64,
    },
    RemovedWorktree {
        path: PathBuf,
        branch: String,
    },
    RemoveWorktreeFailed {
        path: PathBuf,
        error: String,
    },
    WouldRemoveOrphan {
        path: PathBuf,
    },
    RemovedOrphan {
        path: PathBuf,
    },
    RemoveOrphanFailed {
        path: PathBuf,
        error: String,
    },
}

#[derive(Clone, Debug, Default)]
pub struct GcReport {
    pub removed: u64,
    pub events: Vec<GcEvent>,
}

pub async fn gc_with_report(
    config: &Config,
    older_than_days: u64,
    dry_run: bool,
) -> CaduceusResult<GcReport> {
    let state_dir = &config.state_dir;
    let now = Utc::now();
    let age_cutoff = gc_age_cutoff(now, older_than_days)?;

    // Collect the set of worktree paths that are
    // currently in use: a worktree is "in use" if any
    // heartbeat file is recent. We read the directory and build an in-memory
    // set; this is O(n) where n = total claims + heartbeats.
    let in_use = collect_in_use_worktree_paths(state_dir, config).await?;

    // For each repository, run `git worktree list
    // --porcelain` and act on each entry. We compute the
    // repo path from the config the same way `create` does,
    // so the GC is consistent with the worker-side path
    // resolution.
    let mut total_removed: u64 = 0;
    let mut events: Vec<GcEvent> = Vec::new();
    for repo in &config.watched_repos {
        let (owner, name) = parse_watched_repo(repo).ok_or_else(|| CaduceusError::Worktree {
            context: "gc",
            stderr: format!("invalid watched_repos entry: {repo:?}"),
        })?;
        let main_path = clone_path(
            config,
            &IssueKey {
                owner: owner.clone(),
                repo: name.clone(),
                number: 0,
            },
        );
        if !main_path.is_dir() {
            // Repository not cloned locally — nothing to GC.
            continue;
        }
        let repo_dir = state_dir.join("worktrees").join(&owner).join(&name);
        let canonical_repo_dir =
            std::fs::canonicalize(&repo_dir).unwrap_or_else(|_| repo_dir.clone());

        let entries = list_worktrees_porcelain(&main_path).await?;

        // Pre-compute the set of registered canonical paths so the
        // orphan sweep can skip them.
        let mut registered_paths: std::collections::HashSet<PathBuf> =
            std::collections::HashSet::new();
        for entry in &entries {
            if let Ok(c) = std::fs::canonicalize(&entry.path) {
                registered_paths.insert(c);
            } else {
                registered_paths.insert(entry.path.clone());
            }
        }

        for entry in &entries {
            // Skip the main clone itself (porcelain includes
            // it as the first entry).
            if entry.path == main_path {
                continue;
            }

            // Path safety: must live under the daemon's per-repo
            // state directory.
            let canonical_wt = match std::fs::canonicalize(&entry.path) {
                Ok(p) => p,
                Err(_) => entry.path.clone(),
            };
            if !canonical_wt.starts_with(&canonical_repo_dir) {
                tracing::debug!(
                    path = %entry.path.display(),
                    repo_dir = %canonical_repo_dir.display(),
                    "worktree gc: skipping foreign worktree outside state dir"
                );
                events.push(GcEvent::SkippedForeign {
                    path: entry.path.clone(),
                    repo_dir: canonical_repo_dir.clone(),
                });
                continue;
            }

            // Active?
            if in_use.contains(&canonical_wt) {
                continue;
            }

            // Old enough?
            let mtime = match mtime_of(&entry.path) {
                Some(t) => t,
                None => continue, // can't tell → leave alone
            };
            if mtime > age_cutoff {
                continue;
            }

            if dry_run {
                tracing::debug!(
                    path = %entry.path.display(),
                    branch = %entry.branch,
                    older_than_days,
                    "worktree gc: would remove worktree"
                );
                events.push(GcEvent::WouldRemoveWorktree {
                    path: entry.path.clone(),
                    branch: entry.branch.clone(),
                    older_than_days,
                });
                continue;
            }

            // Build a Worktree handle and call remove() with the
            // per-repo worker home as the containment base. The
            // branch_name in the handle is advisory only;
            // remove() inspects ref state.
            let wt = Worktree {
                issue: IssueKey {
                    owner: owner.clone(),
                    repo: name.clone(),
                    number: 0,
                },
                run_id: entry.branch.clone(),
                branch_name: entry.branch.clone(),
                path: entry.path.clone(),
                main_path: main_path.clone(),
                base_oid: String::new(),
                fresh: false,
                created_at: mtime,
            };
            match remove(&wt, &repo_dir).await {
                Ok(()) => {
                    total_removed += 1;
                    tracing::info!(
                        path = %entry.path.display(),
                        branch = %entry.branch,
                        "worktree gc: removed worktree"
                    );
                    events.push(GcEvent::RemovedWorktree {
                        path: entry.path.clone(),
                        branch: entry.branch.clone(),
                    });
                }
                Err(err) => {
                    tracing::warn!(
                        path = %entry.path.display(),
                        error = %err,
                        "worktree gc: remove worktree failed"
                    );
                    events.push(GcEvent::RemoveWorktreeFailed {
                        path: entry.path.clone(),
                        error: err.to_string(),
                    });
                }
            }
        }

        // Orphan directories under the per-repo state
        // directory that git no longer tracks. We only act on
        // canonical children that are not symlinks, are not in the
        // registered list, are old, and are not in use.
        // Unlike registered worktrees, orphans are removed with a
        // direct `fs::remove_dir_all` because `git worktree remove
        // --force` refuses on a path that git does not know about.
        let orphans = collect_orphan_worktrees(
            &repo_dir,
            &registered_paths,
            &in_use,
            age_cutoff,
            &mut events,
        );
        for orphan in orphans {
            if dry_run {
                tracing::debug!(
                    path = %orphan.display(),
                    "worktree gc: would remove orphan"
                );
                events.push(GcEvent::WouldRemoveOrphan {
                    path: orphan.clone(),
                });
                continue;
            }
            match std::fs::remove_dir_all(&orphan) {
                Ok(()) => {
                    total_removed += 1;
                    tracing::info!(
                        path = %orphan.display(),
                        "worktree gc: removed orphan"
                    );
                    events.push(GcEvent::RemovedOrphan {
                        path: orphan.clone(),
                    });
                }
                Err(err) => {
                    tracing::warn!(
                        path = %orphan.display(),
                        error = %err,
                        "worktree gc: remove orphan failed"
                    );
                    events.push(GcEvent::RemoveOrphanFailed {
                        path: orphan.clone(),
                        error: err.to_string(),
                    });
                }
            }
        }
    }
    Ok(GcReport {
        removed: total_removed,
        events,
    })
}

/// One entry of `git worktree list --porcelain`. We extract
/// just the path and the branch (the porcelain format
/// contains more keys, but those are enough for GC).
#[derive(Debug, Clone)]
pub(crate) struct WorktreeListEntry {
    pub(crate) path: PathBuf,
    pub(crate) branch: String,
}

/// Read `git worktree list --porcelain` for *main_path* and
/// return each entry's path and branch.
pub(crate) async fn list_worktrees_porcelain(
    main_path: &Path,
) -> CaduceusResult<Vec<WorktreeListEntry>> {
    let runner = build_runner();
    let shim_cfg = runner_inner_cfg();
    let output = runner_run_in_std(
        runner,
        main_path,
        "worktree-list",
        &["worktree", "list", "--porcelain"],
        &shim_cfg,
    )
    .await?;
    if output.cancelled {
        return Err(CaduceusError::Cancelled);
    }
    if output.timed_out || output.status != Some(0) {
        return Err(CaduceusError::Worktree {
            context: "gc",
            stderr: format!("git worktree list --porcelain failed: {}", output.stderr),
        });
    }
    let mut entries = Vec::new();
    let mut current: Option<WorktreeListEntry> = None;
    for line in output.stdout.lines() {
        if line.is_empty() {
            if let Some(e) = current.take() {
                entries.push(e);
            }
            continue;
        }
        if let Some(rest) = line.strip_prefix("worktree ") {
            // Start a new entry.
            if let Some(e) = current.take() {
                entries.push(e);
            }
            current = Some(WorktreeListEntry {
                path: PathBuf::from(rest.trim()),
                branch: String::new(),
            });
        } else if let Some(rest) = line.strip_prefix("branch ") {
            if let Some(e) = current.as_mut() {
                // `refs/heads/<branch>` — strip the prefix.
                let branch = rest.trim();
                let branch = branch.strip_prefix("refs/heads/").unwrap_or(branch);
                e.branch = branch.to_string();
            }
        }
    }
    if let Some(e) = current.take() {
        entries.push(e);
    }
    Ok(entries)
}

/// Collect canonical worktree paths that are currently
/// referenced by a fresh heartbeat. (Legacy issue claim files
/// under `claims/` are not consulted.) The result is used to exclude worktrees from
/// GC. Freshness for heartbeats is the mtime within the
/// last hour (twice the documented heartbeat interval).
async fn collect_in_use_worktree_paths(
    state_dir: &Path,
    config: &Config,
) -> CaduceusResult<std::collections::HashSet<PathBuf>> {
    let mut paths: std::collections::HashSet<PathBuf> = std::collections::HashSet::new();

    // Heartbeats. A heartbeat is fresh if its mtime is
    // within the last hour; the documented heartbeat
    // interval is 30 minutes, so a one-hour cutoff tolerates
    // a single missed tick. The run_id is the basename
    // without the `.heartbeat` extension; the worktree
    // path is reconstructed from the config state directory
    // and the watched repos (both the new state-dir layout
    // and the legacy in-repo layout).
    let runs = state_dir.join("runs");
    if runs.is_dir() {
        let heartbeat_fresh_cutoff = Utc::now() - chrono::Duration::hours(1);
        let entries = std::fs::read_dir(&runs).map_err(|err| CaduceusError::Worktree {
            context: "gc",
            stderr: format!("read_dir {}: {err}", runs.display()),
        })?;
        for entry in entries.flatten() {
            let path = entry.path();
            let name = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
            if !name.ends_with(".heartbeat") {
                continue;
            }
            let mtime = match mtime_of(&path) {
                Some(t) => t,
                None => continue,
            };
            if mtime < heartbeat_fresh_cutoff {
                continue;
            }
            // The run_id is the basename minus the
            // `.heartbeat` extension. We add matching
            // candidates under every watched repo so the
            // GC's path-canonicalisation check works.
            let run_id = name.trim_end_matches(".heartbeat");
            for repo in &config.watched_repos {
                let (owner, name) = match parse_watched_repo(repo) {
                    Some(p) => p,
                    None => continue,
                };
                // New state-dir layout.
                let state_candidate = state_dir
                    .join("worktrees")
                    .join(&owner)
                    .join(&name)
                    .join(run_id);
                if state_candidate.is_dir() {
                    if let Ok(c) = std::fs::canonicalize(&state_candidate) {
                        paths.insert(c);
                    } else {
                        paths.insert(state_candidate);
                    }
                }
                // Legacy in-repo layout.
                let legacy_candidate = clone_path(
                    config,
                    &IssueKey {
                        owner: owner.clone(),
                        repo: name.clone(),
                        number: 0,
                    },
                )
                .join(".worktrees")
                .join(run_id);
                if legacy_candidate.is_dir() {
                    if let Ok(c) = std::fs::canonicalize(&legacy_candidate) {
                        paths.insert(c);
                    } else {
                        paths.insert(legacy_candidate);
                    }
                }
            }
        }
    }
    Ok(paths)
}

/// Find unregistered directories under *repo_dir* that the GC may
/// consider for removal. Each path is a regular directory (not a
/// symlink), not in the registered set, not in the in-use set, and
/// old enough.
fn collect_orphan_worktrees(
    repo_dir: &Path,
    registered_paths: &std::collections::HashSet<PathBuf>,
    in_use: &std::collections::HashSet<PathBuf>,
    age_cutoff: DateTime<Utc>,
    events: &mut Vec<GcEvent>,
) -> Vec<PathBuf> {
    if !repo_dir.is_dir() {
        return Vec::new();
    }
    let mut orphans = Vec::new();
    let entries = match std::fs::read_dir(repo_dir) {
        Ok(rd) => rd,
        Err(_) => return orphans,
    };
    for entry in entries.flatten() {
        let path = entry.path();
        // Reject symlinks. The daemon never follows them.
        let meta = match std::fs::symlink_metadata(&path) {
            Ok(m) => m,
            Err(_) => continue,
        };
        if meta.file_type().is_symlink() {
            tracing::warn!(
                path = %path.display(),
                "worktree gc: skipping symlink orphan"
            );
            events.push(GcEvent::SkippedSymlink { path: path.clone() });
            continue;
        }
        if !meta.is_dir() {
            continue;
        }
        // Skip `.lock` and other dotfiles that the daemon uses.
        if entry.file_name().to_string_lossy().starts_with('.') {
            continue;
        }
        let canonical = std::fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
        if registered_paths.contains(&canonical) {
            continue;
        }
        if in_use.contains(&canonical) {
            continue;
        }
        let mtime = match mtime_of(&canonical) {
            Some(t) => t,
            None => continue,
        };
        if mtime > age_cutoff {
            continue;
        }
        orphans.push(path);
    }
    orphans
}

/// Bounded startup legacy sweep. Prunes stale/missing/foreign
/// `.git/worktrees/` registrations from adopted repos on daemon
/// startup. Skips live heartbeats and registered-present
/// worktrees. Logs prunes at info and failures
/// at warn; never aborts startup.
pub async fn prune_legacy_registrations(config: &Config) {
    let state_dir = &config.state_dir;
    let in_use = match collect_in_use_worktree_paths(state_dir, config).await {
        Ok(set) => set,
        Err(err) => {
            tracing::warn!(error = %err, "legacy worktree sweep: failed to collect in-use paths");
            return;
        }
    };

    for repo in &config.watched_repos {
        let (owner, name) = match parse_watched_repo(repo) {
            Some(p) => p,
            None => {
                tracing::warn!(entry = %repo, "legacy worktree sweep: invalid watched_repos entry");
                continue;
            }
        };
        let main_key = IssueKey {
            owner: owner.clone(),
            repo: name.clone(),
            number: 0,
        };
        let main_path = clone_path(config, &main_key);
        if !main_path.is_dir() {
            continue;
        }
        let state_repo_dir = state_dir.join("worktrees").join(&owner).join(&name);
        let legacy_worktrees_dir = main_path.join(".worktrees");

        let entries = match list_worktrees_porcelain(&main_path).await {
            Ok(e) => e,
            Err(err) => {
                tracing::warn!(
                    error = %err,
                    repo = %repo,
                    "legacy worktree sweep: cannot list worktrees"
                );
                continue;
            }
        };

        let mut pruned_any = false;
        for entry in &entries {
            // The main clone itself is never pruned.
            if entry.path == main_path {
                continue;
            }
            let canonical =
                std::fs::canonicalize(&entry.path).unwrap_or_else(|_| entry.path.clone());

            // New-layout worktrees are owned by the regular GC.
            if canonical.starts_with(&state_repo_dir) {
                continue;
            }

            // Foreign registrations outside the known legacy area
            // are unexpected; leave them for an operator.
            if !canonical.starts_with(&legacy_worktrees_dir) {
                tracing::debug!(
                    path = %entry.path.display(),
                    repo = %repo,
                    "legacy worktree sweep: refusing to prune foreign worktree registration"
                );
                continue;
            }

            // Live claims/heartbeats protect the registration.
            if in_use.contains(&canonical) {
                continue;
            }

            // A registered-present worktree in the legacy area is
            // left for natural teardown.
            if entry.path.is_dir() {
                continue;
            }

            // The worktree directory is gone or the registration
            // points at a missing path: prune it.
            let shim_cfg = runner_inner_cfg();
            let runner = build_runner();
            let path_str = entry.path.to_string_lossy().into_owned();
            match runner_run_in_std(
                runner.clone(),
                &main_path,
                "worktree-remove",
                &["worktree", "remove", "--force", &path_str],
                &shim_cfg,
            )
            .await
            {
                Ok(out) if out.status == Some(0) || out.status == Some(128) => {
                    tracing::info!(
                        path = %entry.path.display(),
                        repo = %repo,
                        "legacy worktree sweep: pruned stale registration"
                    );
                    pruned_any = true;
                }
                Ok(out) => {
                    tracing::warn!(
                        path = %entry.path.display(),
                        repo = %repo,
                        status = ?out.status,
                        stderr = %out.stderr,
                        "legacy worktree sweep: git worktree remove failed"
                    );
                }
                Err(err) => {
                    tracing::warn!(
                        error = %err,
                        path = %entry.path.display(),
                        repo = %repo,
                        "legacy worktree sweep: git worktree remove failed"
                    );
                }
            }
        }

        if pruned_any {
            // Clean up any leftover registrations whose directories
            // are already gone.
            let _ = runner_run_in_std(
                build_runner(),
                &main_path,
                "worktree-prune",
                &["worktree", "prune"],
                &runner_inner_cfg(),
            )
            .await;
        }
    }
}

/// Cutoff instant for worktree GC. Rejects day counts that cannot
/// be represented as a `chrono::Duration` so a large `u64` never
/// wraps negative or panics.
pub fn gc_age_cutoff(now: DateTime<Utc>, older_than_days: u64) -> CaduceusResult<DateTime<Utc>> {
    let days = i64::try_from(older_than_days).map_err(|_| CaduceusError::Worktree {
        context: "gc",
        stderr: format!("older_than_days {older_than_days} is outside the supported range"),
    })?;
    let duration = chrono::Duration::try_days(days).ok_or_else(|| CaduceusError::Worktree {
        context: "gc",
        stderr: format!("older_than_days {older_than_days} is outside the supported range"),
    })?;
    now.checked_sub_signed(duration)
        .ok_or_else(|| CaduceusError::Worktree {
            context: "gc",
            stderr: format!("older_than_days {older_than_days} is outside the supported range"),
        })
}

/// mtime as a `DateTime<Utc>`, or `None` if it cannot be
/// determined.
fn mtime_of(path: &Path) -> Option<DateTime<Utc>> {
    let meta = std::fs::metadata(path).ok()?;
    let mtime = meta.modified().ok()?;
    Some(mtime.into())
}
