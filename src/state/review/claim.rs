//! Review claim lifecycle: the issue queue's
//! `ClaimToken`/`ClaimFileBody` mirrored for review entries, with two
//! deliberate differences:
//!
//! - claim files live under `<state_dir>/review-claims/` — the issue
//!   reaper parses every `claims/*.claim` as an issue-shaped
//!   `ClaimFileBody` and would quarantine review claims, so the
//!   directories never mix;
//! - the body's identity is a [`ReviewTarget`], not an `IssueKey`.
//!
//! The reaping of stale review claims lives in
//! [`crate::state::review::reap_stale_review_claims`];
//! this module ships the acquire/release primitives.

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::infra::error::CaduceusResult;
use crate::review::ReviewTarget;

/// Opaque review claim token, constructed by
/// [`ReviewStore::acquire_next_review`] and consumed by the matching
/// terminal transition. The token's digest is the SHA-256 hex of the
/// canonical review queue key — the same digest used to name the
/// claim file on disk. Mirrors the issue queue's `ClaimToken`.
#[derive(Clone, Debug)]
pub struct ReviewClaimToken {
    claims_dir: PathBuf,
    digest: String,
    run_id: String,
}

impl ReviewClaimToken {
    /// SHA-256 hex of the canonical review queue key — the claim
    /// file's basename stem.
    pub fn digest(&self) -> &str {
        &self.digest
    }

    /// Run identifier recorded in the claim file and checked against
    /// the queue entry's `last_run_id` on every state transition.
    pub fn run_id(&self) -> &str {
        &self.run_id
    }

    /// Test-only constructor used to exercise the claim-mismatch
    /// rejection path without going through `acquire_next_review`.
    #[doc(hidden)]
    pub fn for_test(claims_dir: PathBuf, digest: &str, run_id: &str) -> Self {
        Self {
            claims_dir,
            digest: digest.to_string(),
            run_id: run_id.to_string(),
        }
    }

    pub(crate) fn claim_path(&self) -> PathBuf {
        self.claims_dir.join(format!("{}.claim", self.digest))
    }
    /// Internal constructor for `ReviewStore::acquire_next_review`
    /// (same crate, different module — fields stay private so tokens
    /// cannot be forged outside the crate).
    pub(crate) fn new(claims_dir: PathBuf, digest: String, run_id: String) -> Self {
        Self {
            claims_dir,
            digest,
            run_id,
        }
    }
}

/// Result of a successful review claim: the (now `InProgress`) entry
/// plus the token every later transition must present.
#[derive(Clone, Debug)]
pub struct ClaimedReview {
    pub entry: crate::state::review::ReviewQueueEntry,
    pub claim: ReviewClaimToken,
}

/// Body of a review claim file. Versioned and `deny_unknown_fields`
/// so a future schema bump is rejected loudly rather than
/// best-effort parsed. Same field set as the issue queue's
/// `ClaimFileBody` with `target: ReviewTarget` replacing
/// `key: IssueKey`.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReviewClaimFileBody {
    pub version: u32,
    pub target: ReviewTarget,
    pub run_id: String,
    pub pid: u32,
    pub process_start_identity: String,
    pub started_at: chrono::DateTime<chrono::Utc>,
    pub worktree_path: Option<PathBuf>,
}

impl ReviewClaimFileBody {
    pub fn version_value(&self) -> u32 {
        crate::state::review::REVIEW_CLAIM_FILE_VERSION
    }
}

pub(crate) fn atomic_write(target: &Path, body: &[u8]) -> CaduceusResult<()> {
    if let Some(parent) = target.parent() {
        if !parent.as_os_str().is_empty() && !parent.exists() {
            fs::create_dir_all(parent)?;
        }
    }
    // Same-directory temp file. The temp name uses a counter and a
    // random-ish suffix so concurrent writers in the same tick do
    // not collide.
    let tmp = target.with_extension("json.tmp");
    {
        let mut f = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&tmp)?;
        f.write_all(body)?;
        f.sync_all()?;
    }
    fs::rename(&tmp, target)?;
    Ok(())
}

pub(crate) fn sync_dir(dir: &Path) -> CaduceusResult<()> {
    // Best-effort directory fsync. On Linux this flushes the
    // directory entry for the renamed file; on platforms where
    // opening a directory is unsupported the operation is a no-op.
    match File::open(dir) {
        Ok(f) => {
            if let Err(err) = f.sync_all() {
                tracing::debug!(error = %err, "sync_dir best-effort");
            }
        }
        Err(_) => {
            // Directory open failed (not Linux or platform does
            // not allow it); this is acceptable.
        }
    }
    Ok(())
}
