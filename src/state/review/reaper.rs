//! Stale review-claim reaping: scans `<state_dir>/review-claims/`,
//! quarantines malformed/future-stamped claim files into
//! `review-claims/corrupt/`, and reverts `InProgress` review
//! entries whose claim process is dead. Moved here from the issue
//! queue reaper in P6-3b (#958); this pass never touches the
//! legacy issue `claims/` directory.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};

use crate::infra::error::{CaduceusError, CaduceusResult};
use crate::state::identity::process_start_identity;
use crate::state::identity::IDENTITY;

use super::claim::{atomic_write, sync_dir};
use super::{
    review_queue_key, ReviewClaimFileBody, ReviewPhase, ReviewStore, REVIEW_CLAIMS_DIRNAME,
    REVIEW_CLAIM_FILE_VERSION,
};

/// Directory under `<state_dir>/review-claims` where
/// malformed/future-stamped claim files are quarantined. The reaper
/// never silently deletes anything — corrupt claims are moved here
/// and the queue file is left untouched.
pub const CLAIMS_CORRUPT_DIRNAME: &str = "corrupt";

/// A timestamp more than this many seconds in the future is
/// considered corrupt rather than immortal. 5 minutes matches
/// the contract; the same threshold the reaper applies across
/// the filesystem.
pub const FUTURE_TIMESTAMP_TOLERANCE_SECS: i64 = 5 * 60;

/// What the reaper did on this tick. `count` is the total number
/// of claim files the reaper removed (reaped or quarantined);
/// `errors` collects per-file diagnostics so a single corrupt
/// claim does not abort the whole pass.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReapReport {
    /// Number of claim files the reaper acted on.
    pub count: u32,
    /// Per-file diagnostic strings. The reaper appends one entry
    /// per file it could not act on, so a partial failure is
    /// visible without losing the rest of the pass.
    pub errors: Vec<String>,
    /// Stale claims reaped (returned to `Queued` for InProgress
    /// entries, or unlinked for residue phases). A sub-count
    /// of `count`.
    pub stale_reaped: u32,
    /// Claim files moved into `review-claims/corrupt/`. A sub-count
    /// of `count`.
    pub quarantined: u32,
}

/// Resolve the quarantine directory, creating it when missing.
/// A symlinked or non-directory `corrupt` entry is refused: the
/// artefact install must never follow a link out of the claims dir.
fn ensure_corrupt_dir(claims_dir: &Path) -> CaduceusResult<PathBuf> {
    let corrupt = claims_dir.join(CLAIMS_CORRUPT_DIRNAME);
    let refuse = |stderr: String| CaduceusError::Queue {
        context: "reap",
        stderr,
    };
    match fs::symlink_metadata(&corrupt) {
        Ok(meta) if meta.file_type().is_symlink() => Err(refuse(format!(
            "refusing to quarantine through symlinked corrupt dir: {}",
            corrupt.display()
        ))),
        Ok(meta) if !meta.is_dir() => Err(refuse(format!(
            "refusing to quarantine through non-directory corrupt entry: {}",
            corrupt.display()
        ))),
        Ok(_) => Ok(corrupt),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            fs::create_dir_all(&corrupt)
                .map_err(|err| refuse(format!("create {}: {err}", corrupt.display())))?;
            let meta = fs::symlink_metadata(&corrupt)
                .map_err(|err| refuse(format!("stat {}: {err}", corrupt.display())))?;
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(refuse(format!(
                    "refusing to quarantine through symlinked corrupt dir: {}",
                    corrupt.display()
                )));
            }
            Ok(corrupt)
        }
        Err(err) => Err(refuse(format!("stat {}: {err}", corrupt.display()))),
    }
}

/// Quarantine a malformed or future-stamped claim file by
/// moving it into `<review-claims>/corrupt/`. The original bytes are
/// preserved verbatim; the file name is suffixed with the current
/// timestamp so a re-quarantine of the same path does not overwrite
/// an existing artefact.
fn quarantine_claim(
    claims_dir: &Path,
    path: &Path,
    bytes: &[u8],
    reason: &str,
) -> CaduceusResult<()> {
    let corrupt = ensure_corrupt_dir(claims_dir)?;
    let stamp = Utc::now().format("%Y%m%dT%H%M%S%3fZ");
    let basename = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("unknown.claim");
    let target = corrupt.join(format!("{basename}.{stamp}.corrupt"));
    let note = format!(
        "<!-- caduceus-reaper\n     reason: {reason}\n     at: {}\n     source: {}\n-->\n",
        Utc::now().to_rfc3339(),
        path.display()
    );
    let mut payload = Vec::with_capacity(bytes.len() + note.len());
    payload.extend_from_slice(note.as_bytes());
    payload.extend_from_slice(bytes);
    atomic_write(&target, &payload)?;
    sync_dir(&corrupt)?;
    let _ = fs::remove_file(path);
    Ok(())
}

/// Reap stale REVIEW claims and quarantine malformed/future-stamped
/// ones. Review claim files live under
/// `<state_dir>/review-claims/` — deliberately separate from the
/// issue `claims/` dir — so the issue reaper never parses a review
/// body as an issue body. The liveness rule is identical
/// (`IDENTITY.is_alive` + [`process_start_identity`] match + age
/// cutoff); the only divergences are the body type
/// ([`ReviewClaimFileBody`]) and the queue lookup key
/// (`review_queue_key(&target)`).
///
/// The queue mutation is serialised by the review store's exclusive
/// `review.lock` section, matching the issue reaper's `state.lock`
/// discipline. Runs under the tick's `LeaderToken`.
pub async fn reap_stale_review_claims(
    state_dir: &Path,
    now: DateTime<Utc>,
    stale_run_hours: u64,
    use_sqlite: bool,
) -> CaduceusResult<ReapReport> {
    let claims_dir = state_dir.join(REVIEW_CLAIMS_DIRNAME);
    let mut report = ReapReport::default();

    // Nothing to do if the claims dir is missing — the daemon
    // may be starting cold.
    if !claims_dir.is_dir() {
        return Ok(report);
    }

    let entries = match fs::read_dir(&claims_dir) {
        Ok(rd) => rd,
        Err(err) => {
            return Err(CaduceusError::Queue {
                context: "reap-review",
                stderr: format!("read_dir {}: {err}", claims_dir.display()),
            });
        }
    };

    let age_cutoff = now - chrono::Duration::seconds(stale_run_hours.saturating_mul(3600) as i64);
    let future_cutoff = now + chrono::Duration::seconds(FUTURE_TIMESTAMP_TOLERANCE_SECS);
    let mut stale: Vec<(PathBuf, ReviewClaimFileBody)> = Vec::new();

    for entry in entries {
        let entry = match entry {
            Ok(e) => e,
            Err(err) => {
                report.errors.push(format!("read_dir: {err}"));
                continue;
            }
        };
        let path = entry.path();
        // Reject symlinks, exactly like the issue reaper — never
        // follow a link out of the review claims dir.
        let meta = match std::fs::symlink_metadata(&path) {
            Ok(m) => m,
            Err(err) => {
                report
                    .errors
                    .push(format!("symlink_metadata {}: {err}", path.display()));
                continue;
            }
        };
        if meta.file_type().is_symlink() {
            report
                .errors
                .push(format!("refusing to act on symlink: {}", path.display()));
            continue;
        }
        let file_name = match path.file_name().and_then(|s| s.to_str()) {
            Some(s) => s.to_string(),
            None => continue,
        };
        // The `corrupt/` subdir is reserved for quarantine
        // outputs, not input — never act on it.
        if file_name == CLAIMS_CORRUPT_DIRNAME {
            continue;
        }
        if !file_name.ends_with(".claim") {
            // Unknown file: report and leave untouched.
            report.errors.push(format!(
                "unknown file in review claims dir: {}",
                path.display()
            ));
            continue;
        }

        let bytes = match fs::read(&path) {
            Ok(b) => b,
            Err(err) => {
                report
                    .errors
                    .push(format!("read {}: {err}", path.display()));
                continue;
            }
        };
        let body: ReviewClaimFileBody = match serde_json::from_slice(&bytes) {
            Ok(b) => b,
            Err(err) => {
                match quarantine_claim(
                    &claims_dir,
                    &path,
                    &bytes,
                    &format!("malformed JSON: {err}"),
                ) {
                    Ok(()) => {
                        report.quarantined += 1;
                        report.count += 1;
                        report
                            .errors
                            .push(format!("malformed {} → quarantined: {err}", path.display()));
                    }
                    Err(qerr) => {
                        report.errors.push(format!(
                            "malformed {} → not quarantined: {err} (quarantine: {qerr})",
                            path.display()
                        ));
                    }
                }
                continue;
            }
        };
        if body.version != REVIEW_CLAIM_FILE_VERSION {
            match quarantine_claim(
                &claims_dir,
                &path,
                &bytes,
                &format!("unsupported claim version {}", body.version),
            ) {
                Ok(()) => {
                    report.quarantined += 1;
                    report.count += 1;
                    report.errors.push(format!(
                        "version mismatch in {}: got {}, expected {}",
                        path.display(),
                        body.version,
                        REVIEW_CLAIM_FILE_VERSION
                    ));
                }
                Err(qerr) => {
                    report.errors.push(format!(
                        "version mismatch in {}: got {}, expected {} (not quarantined: {qerr})",
                        path.display(),
                        body.version,
                        REVIEW_CLAIM_FILE_VERSION
                    ));
                }
            }
            continue;
        }
        if body.started_at > future_cutoff {
            match quarantine_claim(
                &claims_dir,
                &path,
                &bytes,
                &format!(
                    "started_at {} is more than {FUTURE_TIMESTAMP_TOLERANCE_SECS}s in the future",
                    body.started_at
                ),
            ) {
                Ok(()) => {
                    report.quarantined += 1;
                    report.count += 1;
                    report.errors.push(format!(
                        "future started_at in {}: {}",
                        path.display(),
                        body.started_at
                    ));
                }
                Err(qerr) => {
                    report.errors.push(format!(
                        "future started_at in {}: {} (not quarantined: {qerr})",
                        path.display(),
                        body.started_at
                    ));
                }
            }
            continue;
        }
        // Recent enough that the staleness rule does not
        // apply — leave alone, regardless of process identity.
        if body.started_at > age_cutoff {
            continue;
        }
        // Old claim: only stale if the recorded process is
        // dead OR the start identity has changed (pid reuse).
        let recorded_pid_alive = IDENTITY.is_alive(body.pid as i32);
        let recorded_start_matches =
            process_start_identity(state_dir, body.pid) == body.process_start_identity;
        if recorded_pid_alive && recorded_start_matches {
            // Live worker — the claim is valid even if it
            // has been running longer than the threshold.
            continue;
        }
        stale.push((path, body));
    }

    if !stale.is_empty() {
        reap_stale_claims_batch(state_dir, use_sqlite, stale, now, &mut report);
    }

    Ok(report)
}

/// Reap every stale claim collected by one scan pass. The store is
/// opened on the backend the daemon runs and the queue snapshot
/// loaded once for the whole batch: `InProgress` entries are
/// re-submitted for revert in a single exclusive section, which
/// revalidates phase and run id before reverting, and their claim
/// files are unlinked only for keys that section actually
/// reverted — a crash in between leaves stale claims whose
/// entries are already `Queued`, which the next pass unlinks as
/// residue without re-reverting. Orphaned claims (no entry) and
/// claims for entries in any other phase are residue: unlinked
/// with the phase left alone. No worktree teardown here: review
/// worktrees are reclaimed
/// by the step-3.5 `gc_review_worktrees` sweep, so the reaper stays
/// `&Config`-free.
fn reap_stale_claims_batch(
    state_dir: &Path,
    use_sqlite: bool,
    stale: Vec<(PathBuf, ReviewClaimFileBody)>,
    now: DateTime<Utc>,
    report: &mut ReapReport,
) {
    let opened = if use_sqlite {
        ReviewStore::open_sqlite(state_dir)
    } else {
        ReviewStore::open(state_dir)
    };
    let store = match opened {
        Ok(store) => store,
        Err(err) => {
            for (path, _) in &stale {
                report
                    .errors
                    .push(format!("stale reap failed for {}: {err}", path.display()));
            }
            return;
        }
    };
    let snapshot = match store.review_queue_snapshot() {
        Ok(snapshot) => snapshot,
        Err(err) => {
            for (path, _) in &stale {
                report
                    .errors
                    .push(format!("stale reap failed for {}: {err}", path.display()));
            }
            return;
        }
    };

    let mut reverts: Vec<(String, String)> = Vec::new();
    let mut revert_paths: Vec<(String, String, PathBuf)> = Vec::new();
    let mut residue_paths: Vec<(String, String, PathBuf)> = Vec::new();
    for (path, body) in stale {
        let key = review_queue_key(&body.target);
        match snapshot.entries.get(&key) {
            Some(entry)
                if entry.phase == ReviewPhase::InProgress
                    && entry.last_run_id.as_deref() == Some(body.run_id.as_str()) =>
            {
                reverts.push((key.clone(), body.run_id.clone()));
                revert_paths.push((key, body.run_id, path));
            }
            _ => residue_paths.push((key, body.run_id, path)),
        }
    }

    // Unlink only when the file still holds the scanned run: a new
    // run re-claiming the same key rewrites this path, and deleting
    // its claim file would strand a live entry.
    let unlink_unchanged = |path: &Path, run_id: &str| -> bool {
        let Ok(bytes) = fs::read(path) else {
            return false;
        };
        let Ok(current) = serde_json::from_slice::<ReviewClaimFileBody>(&bytes) else {
            return false;
        };
        if current.run_id != run_id {
            return false;
        }
        fs::remove_file(path).is_ok()
    };

    match store.revert_stale_claims_for_reap(&reverts, now) {
        Ok(reverted) => {
            let reverted: HashSet<&str> = reverted.iter().map(String::as_str).collect();
            for (key, run_id, path) in &revert_paths {
                if reverted.contains(key.as_str()) && unlink_unchanged(path, run_id) {
                    report.stale_reaped += 1;
                    report.count += 1;
                }
            }
        }
        Err(err) => {
            for (_, _, path) in &revert_paths {
                report
                    .errors
                    .push(format!("stale reap failed for {}: {err}", path.display()));
            }
        }
    }
    for (_, run_id, path) in &residue_paths {
        if unlink_unchanged(path, run_id) {
            report.stale_reaped += 1;
            report.count += 1;
        }
    }
}
