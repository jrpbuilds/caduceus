//! Stale review-claim reaping: scans `<state_dir>/review-claims/`,
//! quarantines malformed/future-stamped claim files into
//! `review-claims/corrupt/`, and reverts `InProgress` review
//! entries whose claim process is dead. Moved here from the issue
//! queue reaper in P6-3b (#958); this pass never touches the
//! legacy issue `claims/` directory.

use std::fs;
use std::path::Path;

use chrono::{DateTime, Utc};

use crate::infra::error::{CaduceusError, CaduceusResult};
use crate::state::identity::process_start_identity;
use crate::worker::supervisor::process_lifecycle::IDENTITY;

use super::claim::{atomic_write, sync_dir};
use super::{
    review_queue_key, ReviewClaimFileBody, ReviewPhase, ReviewStore, REVIEW_CLAIMS_DIRNAME,
    REVIEW_CLAIM_FILE_VERSION,
};

/// Directory under `<state_dir>/claims` where malformed/future-stamped
/// claim files are quarantined. The reaper never silently deletes
/// anything — corrupt claims are moved here and the queue file is left
/// untouched.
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
    /// Claim files moved into `claims/corrupt/`. A sub-count of
    /// `count`.
    pub quarantined: u32,
}

/// Quarantine a malformed or future-stamped claim file by
/// moving it into `<claims>/corrupt/`. The original bytes are
/// preserved verbatim; the file name is suffixed with the
/// current timestamp so a re-quarantine of the same path does
/// not overwrite an existing artefact.
fn quarantine_claim(
    claims_dir: &Path,
    path: &Path,
    bytes: &[u8],
    reason: &str,
) -> CaduceusResult<()> {
    let corrupt = claims_dir.join(CLAIMS_CORRUPT_DIRNAME);
    fs::create_dir_all(&corrupt).map_err(|err| CaduceusError::Queue {
        context: "reap",
        stderr: format!("create {}: {err}", corrupt.display()),
    })?;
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
                let _ = quarantine_claim(
                    &claims_dir,
                    &path,
                    &bytes,
                    &format!("malformed JSON: {err}"),
                );
                report.quarantined += 1;
                report.count += 1;
                report
                    .errors
                    .push(format!("malformed {} → quarantined: {err}", path.display()));
                continue;
            }
        };
        if body.version != REVIEW_CLAIM_FILE_VERSION {
            let _ = quarantine_claim(
                &claims_dir,
                &path,
                &bytes,
                &format!("unsupported claim version {}", body.version),
            );
            report.quarantined += 1;
            report.count += 1;
            report.errors.push(format!(
                "version mismatch in {}: got {}, expected {}",
                path.display(),
                body.version,
                REVIEW_CLAIM_FILE_VERSION
            ));
            continue;
        }
        if body.started_at > future_cutoff {
            let _ = quarantine_claim(
                &claims_dir,
                &path,
                &bytes,
                &format!(
                    "started_at {} is more than {FUTURE_TIMESTAMP_TOLERANCE_SECS}s in the future",
                    body.started_at
                ),
            );
            report.quarantined += 1;
            report.count += 1;
            report.errors.push(format!(
                "future started_at in {}: {}",
                path.display(),
                body.started_at
            ));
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
        // Stale. Reap.
        match reap_one_stale_review_claim(&claims_dir, &path, &body, now).await {
            Ok(()) => {
                report.stale_reaped += 1;
                report.count += 1;
            }
            Err(err) => {
                report
                    .errors
                    .push(format!("stale reap failed for {}: {err}", path.display()));
            }
        }
    }

    Ok(report)
}

/// Reap a single stale review claim. The caller has already
/// determined staleness; this is the per-file teardown. The queue
/// revert mirrors the former issue reaper: an `InProgress` entry is
/// returned to `Queued` with `next_attempt_at = now` and `attempts`
/// untouched (no retry-budget burn). For any other phase the claim
/// is just residue — it is unlinked and the phase is left alone.
///
/// No worktree teardown here (Decision 4): review
/// worktrees are reclaimed by the step-3.5 `gc_review_worktrees`
/// sweep, so the reaper stays `&Config`-free.
async fn reap_one_stale_review_claim(
    claims_dir: &Path,
    claim_path: &Path,
    body: &ReviewClaimFileBody,
    now: DateTime<Utc>,
) -> CaduceusResult<()> {
    // 1. Find the queue entry. If no entry exists, the claim is
    //    orphaned — there is nothing to revert. Unlink the
    //    claim and return.
    let parent = claims_dir.parent().unwrap_or(claims_dir);
    let store = ReviewStore::open(parent)?;
    let snapshot = store.review_queue_snapshot()?;
    let key = review_queue_key(&body.target);
    let entry = match snapshot.entries.get(&key) {
        Some(e) => e,
        None => {
            // Orphaned claim with no queue entry. Unlink and
            // continue.
            let _ = fs::remove_file(claim_path);
            return Ok(());
        }
    };

    // 2. Update the queue. If the entry is `InProgress`, return
    //    to `Queued` without incrementing attempts. For any
    //    other phase, leave the phase alone (the entry is
    //    already durable) — the claim file is just residue.
    if entry.phase == ReviewPhase::InProgress {
        store.revert_stale_claim_for_reap(&key, &body.run_id, now)?;
    }

    // 3. Unlink the claim file. The state is already durable
    //    by this point; a final unlink failure surfaces as a
    //    reaper warning, not a fatal error.
    let _ = fs::remove_file(claim_path);
    Ok(())
}
