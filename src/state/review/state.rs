//! Per-`(repo, pr)` review state store and the [`ReviewStore`]
//! facade over both backends: the JSON side is
//! v1-born versioned files under `<state_dir>/review.lock`; the
//! SQLite side is matching tables in the same `state.db`.
//!
//! Connection discipline: every load/persist helper takes a
//! [`ReviewConn`] so SQLite operations run on the SAME connection
//! that `with_exclusive` opened and started `BEGIN IMMEDIATE` on —
//! one operation = one connection = one transaction, with no
//! thread-local machinery (review mutations are single-shot and
//! never nest).

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use fs2::FileExt;
use rusqlite::params;

use super::claim::{atomic_write, sync_dir};
use super::{
    bounded_string, require_review_file_version, review_queue_key, review_state_key,
    validate_history_row, validated_review_state, CiRejection, CiRejectionFile, ClaimedReview,
    EnqueueReason, ReviewClaimFileBody, ReviewClaimToken, ReviewEnqueueOutcome, ReviewHistoryFile,
    ReviewHistoryRow, ReviewPhase, ReviewQueueEntry, ReviewQueueState, ReviewRemoveOutcome,
    ReviewReprocessOutcome, ReviewResetOutcome, REVIEW_CI_REJECTIONS_FILENAME,
    REVIEW_CI_REJECTIONS_FILE_VERSION, REVIEW_CLAIMS_DIRNAME, REVIEW_CLAIM_FILE_VERSION,
    REVIEW_HISTORY_FILENAME, REVIEW_HISTORY_FILE_VERSION, REVIEW_LOCK_FILENAME,
    REVIEW_QUEUE_FILENAME, REVIEW_QUEUE_FILE_VERSION, REVIEW_STATE_FILENAME,
    REVIEW_STATE_FILE_VERSION,
};
use crate::infra::error::{scrub, CaduceusError, CaduceusResult};
use crate::review::{
    RepositoryId, ReviewState, ReviewTarget, MAX_REPO_COMPONENT_BYTES, MAX_SHA_BYTES,
};
use crate::state::identity::process_start_identity;

// Parse / serialize (pure functions; the test seam)

/// Parse + validate `review_queue.json` from text. Strict at every
/// layer: unknown fields rejected by serde, envelope version must
/// equal [`REVIEW_QUEUE_FILE_VERSION`] (either direction is
/// unsupported — these files are born at v1 with their first
/// reader), every entry validated, and every map key must equal the
/// canonical [`review_queue_key`] of its entry.
pub fn parse_review_queue_state(text: &str) -> CaduceusResult<ReviewQueueState> {
    const SCOPE: &str = "<review-queue>";
    let state: ReviewQueueState =
        serde_json::from_str(text).map_err(|err| CaduceusError::StateCorrupt {
            path: PathBuf::from(SCOPE),
            message: format!("review queue JSON parse: {err}"),
        })?;
    require_review_file_version(SCOPE, state.version, REVIEW_QUEUE_FILE_VERSION)?;
    for (map_key, entry) in &state.entries {
        let expected = review_queue_key(&entry.target);
        if map_key != &expected {
            return Err(CaduceusError::StateCorrupt {
                path: PathBuf::from(SCOPE),
                message: format!(
                    "review queue map key {map_key:?} does not match entry {expected}"
                ),
            });
        }
        crate::review::validate_review_target(&entry.target).map_err(|e| {
            CaduceusError::StateCorrupt {
                path: PathBuf::from(SCOPE),
                message: format!("review queue entry invalid: {e}"),
            }
        })?;
        if entry.review_generation == 0 {
            return Err(CaduceusError::StateCorrupt {
                path: PathBuf::from(SCOPE),
                message: format!("review queue entry {map_key} has review_generation 0"),
            });
        }
    }
    Ok(state)
}

/// Serialize the review queue state to canonical one-line JSON.
pub fn serialize_review_queue_state(state: &ReviewQueueState) -> CaduceusResult<String> {
    serde_json::to_string(state).map_err(|err| CaduceusError::StateCorrupt {
        path: PathBuf::from("<review-queue>"),
        message: format!("review queue JSON serialize: {err}"),
    })
}

/// Parse + validate `review_state.json` from text (same strictness
/// contract as [`parse_review_queue_state`]; map keys are the
/// lowercase [`review_state_key`] form).
pub fn parse_review_state_map(text: &str) -> CaduceusResult<ReviewStateMap> {
    const SCOPE: &str = "<review-state>";
    let map: ReviewStateMap =
        serde_json::from_str(text).map_err(|err| CaduceusError::StateCorrupt {
            path: PathBuf::from(SCOPE),
            message: format!("review state JSON parse: {err}"),
        })?;
    require_review_file_version(SCOPE, map.version, REVIEW_STATE_FILE_VERSION)?;
    for (map_key, state) in &map.states {
        let expected = review_state_key(&state.repository, state.pull_request);
        if map_key != &expected {
            return Err(CaduceusError::StateCorrupt {
                path: PathBuf::from(SCOPE),
                message: format!(
                    "review state map key {map_key:?} does not match entry {expected}"
                ),
            });
        }
        validated_review_state(state)?;
    }
    Ok(map)
}

/// Serialize the review state map to canonical one-line JSON.
pub fn serialize_review_state_map(map: &ReviewStateMap) -> CaduceusResult<String> {
    serde_json::to_string(map).map_err(|err| CaduceusError::StateCorrupt {
        path: PathBuf::from("<review-state>"),
        message: format!("review state JSON serialize: {err}"),
    })
}

/// Parse + validate `review_history.json` from text: append order is
/// the row order, and every row's identity fields and durable result
/// blob are validated.
pub fn parse_review_history(text: &str) -> CaduceusResult<ReviewHistoryFile> {
    const SCOPE: &str = "<review-history>";
    let file: ReviewHistoryFile =
        serde_json::from_str(text).map_err(|err| CaduceusError::StateCorrupt {
            path: PathBuf::from(SCOPE),
            message: format!("review history JSON parse: {err}"),
        })?;
    require_review_file_version(SCOPE, file.version, REVIEW_HISTORY_FILE_VERSION)?;
    for row in &file.rows {
        validate_history_row(row)?;
    }
    Ok(file)
}

/// Serialize the review history to canonical one-line JSON.
pub fn serialize_review_history(file: &ReviewHistoryFile) -> CaduceusResult<String> {
    serde_json::to_string(file).map_err(|err| CaduceusError::StateCorrupt {
        path: PathBuf::from("<review-history>"),
        message: format!("review history JSON serialize: {err}"),
    })
}

/// Parse + validate `review_ci_rejections.json`.
pub fn parse_review_ci_rejections(text: &str) -> CaduceusResult<CiRejectionFile> {
    const SCOPE: &str = "<review-ci-rejections>";
    let file: CiRejectionFile =
        serde_json::from_str(text).map_err(|err| CaduceusError::StateCorrupt {
            path: PathBuf::from(SCOPE),
            message: format!("review CI rejections JSON parse: {err}"),
        })?;
    require_review_file_version(SCOPE, file.version, REVIEW_CI_REJECTIONS_FILE_VERSION)?;
    for row in &file.rejections {
        validate_ci_rejection(row)?;
    }
    Ok(file)
}

/// Serialize the CI-rejection set to canonical one-line JSON.
pub fn serialize_review_ci_rejections(file: &CiRejectionFile) -> CaduceusResult<String> {
    serde_json::to_string(file).map_err(|err| CaduceusError::StateCorrupt {
        path: PathBuf::from("<review-ci-rejections>"),
        message: format!("review CI rejections JSON serialize: {err}"),
    })
}

fn validate_ci_rejection(row: &CiRejection) -> CaduceusResult<()> {
    const SCOPE: &str = "<review-ci-rejections>";
    bounded_string(
        SCOPE,
        "repository.owner",
        &row.repository.owner,
        MAX_REPO_COMPONENT_BYTES,
    )?;
    bounded_string(
        SCOPE,
        "repository.repo",
        &row.repository.repo,
        MAX_REPO_COMPONENT_BYTES,
    )?;
    bounded_string(SCOPE, "head_sha", &row.head_sha, MAX_SHA_BYTES)?;
    Ok(())
}

// Connection handle

/// Versioned `review_state.json` envelope: one `ReviewState` per
/// `(repo, pr)`, keyed by the lowercase [`review_state_key`] form.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReviewStateMap {
    pub version: u32,
    pub states: BTreeMap<String, ReviewState>,
}

impl ReviewStateMap {
    pub fn empty() -> Self {
        Self {
            version: REVIEW_STATE_FILE_VERSION,
            states: BTreeMap::new(),
        }
    }
}

/// The connection a load/persist helper must use. `Json` carries no
/// connection; `Sqlite` borrows the one connection the enclosing
/// section opened (inside `with_exclusive` that connection is inside
/// its `BEGIN IMMEDIATE` transaction, so the writes join it).
enum ReviewConn<'a> {
    Json,
    Sqlite(&'a rusqlite::Connection),
}

// ReviewStore facade

/// Back-end implementation for [`ReviewStore`].
#[derive(Debug)]
enum ReviewStoreBackend {
    /// Review JSON sidecars per the module docs; lock = `review.lock`.
    Json,
    /// Matching tables in `state.db`.
    Sqlite,
}

/// Handle over the review-era stores (queue, per-PR state,
/// append-only history, CI-rejection set), mirroring
/// the former issue queue store's shape. JSON mutations
/// serialise on an exclusive `flock` of `<state_dir>/review.lock`
/// (deliberately NOT `state.lock`, so the two failure domains never
/// nest); SQLite mutations run one `BEGIN IMMEDIATE` per operation.
#[derive(Debug)]
pub struct ReviewStore {
    state_dir: PathBuf,
    claims_dir: PathBuf,
    backend: ReviewStoreBackend,
}

impl ReviewStore {
    /// Open the JSON-backed store. Creates the state directory and
    /// `review-claims/` if missing, then forces a validated load of
    /// every review sidecar so a corrupt file is reported at open
    /// time. A missing file is the empty envelope.
    pub fn open(state_dir: &Path) -> CaduceusResult<Self> {
        fs::create_dir_all(state_dir)?;
        let claims_dir = state_dir.join(REVIEW_CLAIMS_DIRNAME);
        fs::create_dir_all(&claims_dir)?;
        let store = Self {
            state_dir: state_dir.to_path_buf(),
            claims_dir,
            backend: ReviewStoreBackend::Json,
        };
        store.load_queue(&ReviewConn::Json)?;
        store.load_state_map(&ReviewConn::Json)?;
        store.load_history(&ReviewConn::Json)?;
        store.load_ci_rejections(&ReviewConn::Json)?;
        store.reconcile_json_generation_drift()?;
        Ok(store)
    }

    // JSON pair-write recovery: enqueue/reprocess persist the
    // queue first (commit point) and the state map second, so a
    // crash between the renames leaves the per-PR state row
    // missing or at an older generation than the newest queue
    // entry. Align the state row forward to that generation
    // (re-arming publication and the check lane exactly as the
    // interrupted write would have). Idempotent; no write when
    // generations already agree. SQLite needs no reconcile —
    // its pair writes commit in one transaction.
    fn reconcile_json_generation_drift(&self) -> CaduceusResult<()> {
        self.with_exclusive(|store, conn| {
            let queue = store.load_queue(conn)?;
            let mut states = store.load_state_map(conn)?;
            let mut newest: BTreeMap<String, (u64, RepositoryId, u64)> = BTreeMap::new();
            for entry in queue.entries.values() {
                let state_key =
                    review_state_key(&entry.target.repository, entry.target.pull_request);
                let slot = newest.entry(state_key).or_insert((
                    0,
                    entry.target.repository.clone(),
                    entry.target.pull_request,
                ));
                if entry.review_generation > slot.0 {
                    *slot = (
                        entry.review_generation,
                        entry.target.repository.clone(),
                        entry.target.pull_request,
                    );
                }
            }
            let mut repaired: Vec<String> = Vec::new();
            for (state_key, (generation, repository, pull_request)) in newest {
                match states.states.get_mut(&state_key) {
                    None => {
                        states.states.insert(
                            state_key.clone(),
                            ReviewState::new(repository, pull_request, generation),
                        );
                        repaired.push(state_key);
                    }
                    Some(state) if state.review_generation < generation => {
                        state.review_generation = generation;
                        state.publication_state = crate::review::PublicationState::Pending;
                        state.publication_attempt_count = 0;
                        state.next_publish_at = None;
                        state.last_publish_error = None;
                        crate::review::CheckFields::reset_for_generation(generation)
                            .apply_to(state);
                        repaired.push(state_key);
                    }
                    Some(_) => {}
                }
            }
            if !repaired.is_empty() {
                tracing::warn!(
                    repaired = ?repaired,
                    "reconciled JSON review state generations to the queue commit point"
                );
                store.persist_state_map(conn, &states)?;
            }
            Ok(())
        })
    }

    /// Open a SQLite-backed store. Ensures the database schema
    /// (v1 tables are created on first open; a mismatched store is
    /// refused without mutation), then forces a validated load of
    /// every review table. Claim files remain on disk for both
    /// backends.
    pub fn open_sqlite(state_dir: &Path) -> CaduceusResult<Self> {
        fs::create_dir_all(state_dir)?;
        let claims_dir = state_dir.join(REVIEW_CLAIMS_DIRNAME);
        fs::create_dir_all(&claims_dir)?;
        // Open once to create/validate the schema;
        // operations below open their own short-lived connections so
        // the store stays Send/Sync.
        let conn = crate::state::store::open_in(state_dir)?;
        let store = Self {
            state_dir: state_dir.to_path_buf(),
            claims_dir,
            backend: ReviewStoreBackend::Sqlite,
        };
        store.load_queue(&ReviewConn::Sqlite(&conn))?;
        store.load_state_map(&ReviewConn::Sqlite(&conn))?;
        store.load_history(&ReviewConn::Sqlite(&conn))?;
        store.load_ci_rejections(&ReviewConn::Sqlite(&conn))?;
        Ok(store)
    }

    /// Directory backing this store.
    pub fn state_dir(&self) -> PathBuf {
        self.state_dir.clone()
    }

    /// Review claims directory (`<state_dir>/review-claims`).
    pub fn claims_dir(&self) -> PathBuf {
        self.claims_dir.clone()
    }

    // load helpers

    fn load_queue(&self, conn: &ReviewConn) -> CaduceusResult<ReviewQueueState> {
        match conn {
            ReviewConn::Json => load_queue_json(&self.state_dir.join(REVIEW_QUEUE_FILENAME)),
            ReviewConn::Sqlite(conn) => load_queue_sqlite(conn, &self.state_dir),
        }
    }

    fn load_state_map(&self, conn: &ReviewConn) -> CaduceusResult<ReviewStateMap> {
        match conn {
            ReviewConn::Json => load_state_map_json(&self.state_dir.join(REVIEW_STATE_FILENAME)),
            ReviewConn::Sqlite(conn) => load_state_map_sqlite(conn, &self.state_dir),
        }
    }

    fn load_history(&self, conn: &ReviewConn) -> CaduceusResult<ReviewHistoryFile> {
        match conn {
            ReviewConn::Json => load_history_json(&self.state_dir.join(REVIEW_HISTORY_FILENAME)),
            ReviewConn::Sqlite(conn) => load_history_sqlite(conn, &self.state_dir),
        }
    }

    /// Run a parameterized `review_history` SELECT on an open
    /// connection and decode every row. Callers supply the
    /// indexed WHERE clause; order is the caller's `ORDER BY`.
    fn query_history_sqlite(
        &self,
        conn: &rusqlite::Connection,
        sql: &str,
        params: impl rusqlite::Params,
    ) -> CaduceusResult<Vec<ReviewHistoryRow>> {
        let db_path = self.state_dir.join(crate::state::store::DB_FILENAME);
        let mut stmt = conn.prepare(sql).map_err(|e| {
            corrupt(
                &db_path,
                format!("cannot prepare review_history select: {e}"),
            )
        })?;
        let mut rows = stmt
            .query(params)
            .map_err(|e| corrupt(&db_path, format!("cannot read review_history: {e}")))?;
        let mut out = Vec::new();
        while let Some(row) = rows
            .next()
            .map_err(|e| corrupt(&db_path, format!("cannot read review_history: {e}")))?
        {
            out.push(decode_history_row(row, &db_path)?);
        }
        Ok(out)
    }

    fn load_ci_rejections(&self, conn: &ReviewConn) -> CaduceusResult<CiRejectionFile> {
        match conn {
            ReviewConn::Json => {
                load_ci_rejections_json(&self.state_dir.join(REVIEW_CI_REJECTIONS_FILENAME))
            }
            ReviewConn::Sqlite(conn) => load_ci_rejections_sqlite(conn, &self.state_dir),
        }
    }

    // CI rejections

    /// Head SHAs recorded as CI-failed for one `(repo, pr)`.
    pub fn ci_rejected_head_shas(
        &self,
        repo: &RepositoryId,
        pr: u64,
    ) -> CaduceusResult<Vec<String>> {
        self.with_shared(|store, conn| match conn {
            ReviewConn::Json => {
                let file = store.load_ci_rejections(conn)?;
                Ok(file.head_shas_for(repo, pr).into_iter().collect())
            }
            ReviewConn::Sqlite(sqlite) => {
                load_ci_rejected_shas_sqlite(sqlite, &store.state_dir, repo, pr)
            }
        })
    }

    /// Record a CI-failed head SHA. First Failure stamps a 2-minute
    /// backoff; a later Failure on the same key bumps the schedule.
    /// Persist happens inside the exclusive section before the
    /// caller emits the skip event.
    pub fn record_ci_rejection(
        &self,
        repo: &RepositoryId,
        pr: u64,
        head_sha: &str,
    ) -> CaduceusResult<()> {
        self.record_ci_rejection_with_pr_updated_at(repo, pr, head_sha, Utc::now(), None)
    }

    /// [`Self::record_ci_rejection`] at a caller-supplied instant so
    /// discovery backoff uses the same clock as the poll.
    pub fn record_ci_rejection_at(
        &self,
        repo: &RepositoryId,
        pr: u64,
        head_sha: &str,
        now: DateTime<Utc>,
    ) -> CaduceusResult<()> {
        self.record_ci_rejection_with_pr_updated_at(repo, pr, head_sha, now, None)
    }

    pub fn record_ci_rejection_with_pr_updated_at(
        &self,
        repo: &RepositoryId,
        pr: u64,
        head_sha: &str,
        now: DateTime<Utc>,
        pr_updated_at: Option<DateTime<Utc>>,
    ) -> CaduceusResult<()> {
        // Persist owner/repo in the same lowercase form as
        // `review_state_key` so JSON and SQLite agree.
        let rejection = CiRejection {
            repository: RepositoryId {
                owner: repo.owner.to_ascii_lowercase(),
                repo: repo.repo.to_ascii_lowercase(),
            },
            pull_request: pr,
            head_sha: head_sha.to_string(),
            first_rejected_at: None,
            last_checked_at: None,
            recheck_count: 0,
            next_recheck_at: None,
            pr_updated_at,
        };
        validate_ci_rejection(&rejection)?;
        self.with_exclusive(|store, conn| {
            let mut file = store.load_ci_rejections(conn)?;
            file.record_failure(rejection, now);
            store.persist_ci_rejections(conn, &file)
        })
    }

    /// One durable CI-rejection record, if present.
    pub fn ci_rejection(
        &self,
        repo: &RepositoryId,
        pr: u64,
        head_sha: &str,
    ) -> CaduceusResult<Option<CiRejection>> {
        self.with_shared(|store, conn| {
            let file = store.load_ci_rejections(conn)?;
            Ok(file.get(repo, pr, head_sha).cloned())
        })
    }

    /// Clear a recorded CI rejection for one head SHA (the gate
    /// re-fetched the head and its rollup is no longer Failure).
    /// A missing record is a no-op (no persist). Mirrors
    /// `record_ci_rejection`'s lowercase identity normalization.
    pub fn clear_ci_rejection(
        &self,
        repo: &RepositoryId,
        pr: u64,
        head_sha: &str,
    ) -> CaduceusResult<()> {
        let repository = RepositoryId {
            owner: repo.owner.to_ascii_lowercase(),
            repo: repo.repo.to_ascii_lowercase(),
        };
        self.with_exclusive(|store, conn| {
            let mut file = store.load_ci_rejections(conn)?;
            if file.remove(&repository, pr, head_sha) {
                store.persist_ci_rejections(conn, &file)?;
            }
            Ok(())
        })
    }

    pub fn prune_ci_rejections_for_repo(
        &self,
        repo: &RepositoryId,
        open_pr_heads: &BTreeMap<u64, Option<String>>,
        allow_prune_missing_prs: bool,
    ) -> CaduceusResult<usize> {
        // Shared pre-check: idle polls with nothing stale must not
        // take the exclusive lock (or a SQLite write transaction).
        let would_prune = self.with_shared(|store, conn| {
            let mut file = store.load_ci_rejections(conn)?;
            Ok(file.prune_for_repo_open_prs(repo, open_pr_heads, allow_prune_missing_prs))
        })?;
        if would_prune == 0 {
            return Ok(0);
        }
        self.with_exclusive(|store, conn| {
            let mut file = store.load_ci_rejections(conn)?;
            let pruned = file.prune_for_repo_open_prs(repo, open_pr_heads, allow_prune_missing_prs);
            if pruned > 0 {
                store.persist_ci_rejections(conn, &file)?;
            }
            Ok(pruned)
        })
    }

    pub fn prune_expired_ci_rejections(&self, cutoff: DateTime<Utc>) -> CaduceusResult<usize> {
        let would_prune = self.with_shared(|store, conn| {
            let mut file = store.load_ci_rejections(conn)?;
            Ok(file.prune_expired(cutoff))
        })?;
        if would_prune == 0 {
            return Ok(0);
        }
        self.with_exclusive(|store, conn| {
            let mut file = store.load_ci_rejections(conn)?;
            let pruned = file.prune_expired(cutoff);
            if pruned > 0 {
                store.persist_ci_rejections(conn, &file)?;
            }
            Ok(pruned)
        })
    }

    // review queue

    /// Snapshot the review queue (validated load; never writes).
    pub fn review_queue_snapshot(&self) -> CaduceusResult<ReviewQueueState> {
        self.with_shared(|store, conn| store.load_queue(conn))
    }

    /// Reaper-only batched revert: return each listed `InProgress`
    /// review entry to `Queued` with `next_attempt_at = now` and
    /// `attempts` deliberately UNCHANGED — the stale-claim reaper
    /// never burns retry budget. The caller has already determined
    /// staleness (and `InProgress` phase from one snapshot); this is
    /// the queue-mutation half of the stale-claim reap, applied to
    /// every stale claim in one load/persist inside the store's
    /// exclusive section (`review.lock` flock / `BEGIN IMMEDIATE`)
    /// so a reap pass does not reload and rewrite the whole queue
    /// once per claim. A key listed more than once keeps the first
    /// `run_id`, matching a fresh snapshot that would no longer see
    /// the entry as `InProgress` after the first revert. Keys with
    /// no entry are skipped.
    ///
    /// Phase and run id are revalidated inside the exclusive
    /// section, so a completion or re-claim that landed after the
    /// caller's snapshot is never reverted. Returns only the keys
    /// actually reverted; the caller may unlink claim files for
    /// those keys alone.
    pub fn revert_stale_claims_for_reap(
        &self,
        reverts: &[(String, String)],
        now: DateTime<Utc>,
    ) -> CaduceusResult<Vec<String>> {
        self.with_exclusive(|store, conn| {
            let mut queue = store.load_queue(conn)?;
            let mut applied: Vec<&str> = Vec::new();
            let mut reverted: Vec<String> = Vec::new();
            for (key, run_id) in reverts {
                if applied.contains(&key.as_str()) {
                    continue;
                }
                applied.push(key);
                let Some(e) = queue.entries.get_mut(key) else {
                    continue;
                };
                if e.phase != ReviewPhase::InProgress
                    || e.last_run_id.as_deref() != Some(run_id.as_str())
                {
                    continue;
                }
                e.phase = ReviewPhase::Queued;
                e.last_run_id = None;
                e.last_error = Some(format!("reaper: stale claim for run {run_id}"));
                e.next_attempt_at = Some(now);
                e.updated_at = now;
                reverted.push(key.clone());
            }
            if !reverted.is_empty() {
                store.persist_queue(conn, &queue)?;
            }
            Ok(reverted)
        })
    }

    /// Enqueue a new review target with the auto-discovery reason.
    /// See [`Self::enqueue_review_with_reason`] for the explicit
    /// same-SHA re-review path.
    pub fn enqueue_review(&self, target: &ReviewTarget) -> CaduceusResult<ReviewEnqueueOutcome> {
        self.enqueue_review_with_reason(target, EnqueueReason::AutoDiscovery)
    }

    /// Enqueue a new review target with an explicit reason. When
    /// `reason == EnqueueReason::ExplicitUserRequest`, the active-entry
    /// dedup is BYPASSED for `Queued` entries: a new queue entry is
    /// inserted (generation bumped, publication re-armed) even when a
    /// `Queued` entry for the same key already exists — the existing
    /// entry is replaced in place. This is the deliberate same-SHA
    /// re-review path.
    ///
    /// An `InProgress` entry is NEVER replaced, for EITHER reason
    /// (review feedback): the replacement would orphan the
    /// running claim — the terminal transition would fail
    /// `review-claim-terminal-mismatch`, the digest-keyed claim file
    /// would never be unlinked, and every later `acquire_next_review`
    /// would hit the `O_EXCL` `AlreadyExists` on the same claim file,
    /// permanently wedging the requested re-review until daemon
    /// restart. Instead the enqueue returns
    /// [`ReviewEnqueueOutcome::AlreadyPresent`]; the caller (the
    /// trusted-comment listener) treats that as a benign skip and the
    /// trigger re-fires once the active run completes.
    ///
    /// For `EnqueueReason::AutoDiscovery` the behaviour is exactly the
    /// legacy `enqueue_review`: returns
    /// [`ReviewEnqueueOutcome::AlreadyPresent`] when an ACTIVE,
    /// `Done`, or terminal entry already exists for the same
    /// canonical review key — polling never resurrects a finished
    /// or failed entry in place (generation bump + `attempts: 0`
    /// reset); recovery is reset / reprocess / explicit request.
    ///
    /// The queue entry and the state row carry the SAME
    /// `review_generation` whenever both writes complete. SQLite
    /// commits them in one transaction; JSON persists queue first
    /// (the commit point), then state — a crash between the two
    /// renames leaves the state row behind, and
    /// [`Self::open`] reconciles it forward to the queue entry's
    /// generation on the next open. This is the load-bearing
    /// invariant for the stale-publication guard.
    ///
    /// This method is also the integration seam for future GitHub App
    /// re-run controls: an App webhook handler calls it with
    /// the same reason, bypassing the comment-scan listener entirely.
    pub fn enqueue_review_with_reason(
        &self,
        target: &ReviewTarget,
        reason: EnqueueReason,
    ) -> CaduceusResult<ReviewEnqueueOutcome> {
        crate::review::validate_review_target(target)?;
        self.with_exclusive(|store, conn| {
            let mut queue = store.load_queue(conn)?;
            let mut states = store.load_state_map(conn)?;
            let now = Utc::now();
            let key = review_queue_key(target);

            // In-flight guard (review feedback): never replace
            // an InProgress entry, for either reason. Replacing it
            // orphans the running claim (terminal mismatch + a
            // never-unlinked digest-keyed claim file) and wedges the
            // re-review until daemon restart. `AlreadyPresent` lets
            // the caller skip benignly and re-fire after completion.
            if let Some(existing) = queue.entries.get(&key) {
                if existing.phase == ReviewPhase::InProgress {
                    return Ok(ReviewEnqueueOutcome::AlreadyPresent);
                }
            }

            // Same-key dedup for auto-discovery: active, `Done`,
            // and terminal entries all block. Without the terminal
            // arm, every poll after a failure would replace the
            // entry in place (generation bump + `attempts: 0`),
            // resurrecting a finished review forever.
            // `ExplicitUserRequest` deliberately bypasses this for
            // Queued entries: the existing entry is REPLACED below
            // (same key, new generation) instead of returning
            // `AlreadyPresent`. The auto path always sets
            // `AutoDiscovery` and always hits this check: polling
            // never triggers same-SHA re-review.
            if reason == EnqueueReason::AutoDiscovery {
                if let Some(existing) = queue.entries.get(&key) {
                    if existing.phase.is_active()
                        || existing.phase.is_terminal()
                        || existing.phase == ReviewPhase::Done
                    {
                        return Ok(ReviewEnqueueOutcome::AlreadyPresent);
                    }
                }
            }

            let state_key = review_state_key(&target.repository, target.pull_request);
            let generation = match states.states.get_mut(&state_key) {
                Some(existing_state) => {
                    let generation = existing_state.review_generation + 1;
                    existing_state.review_generation = generation;
                    // Re-arm publication for the new generation:
                    // without the reset a `Published` row
                    // from generation N would permanently block
                    // generation N+1's publication, and retry debt from
                    // the old generation would be stale. The reset is
                    // inside the same exclusive section as the bump;
                    // on JSON the queue rename commits first and
                    // `open` reconciles this reset forward if a
                    // crash lands between the renames.
                    existing_state.publication_state = crate::review::PublicationState::Pending;
                    existing_state.publication_attempt_count = 0;
                    existing_state.next_publish_at = None;
                    existing_state.last_publish_error = None;
                    // Reset the check lane for the successor
                    // generation in the same atomic section. The
                    // dropped predecessor binding is superseded
                    // upstream by the check-lane scan before the
                    // successor POST: `supersede_predecessor`
                    // reads the predecessor head from history
                    // (retained across this reset) and
                    // supersede-completes its live run via
                    // list-adopt. Stale-generation bindings that
                    // were never reset are covered by the startup
                    // orphan sweep's stale-generation branch.
                    crate::review::CheckFields::reset_for_generation(generation)
                        .apply_to(existing_state);
                    generation
                }
                None => {
                    let fresh = ReviewState::new(target.repository.clone(), target.pull_request, 1);
                    states.states.insert(state_key, fresh);
                    1
                }
            };

            queue.entries.insert(
                key,
                ReviewQueueEntry {
                    target: target.clone(),
                    phase: ReviewPhase::Queued,
                    attempts: 0,
                    last_error: None,
                    last_run_id: None,
                    next_attempt_at: None,
                    queued_at: now,
                    updated_at: now,
                    review_generation: generation,
                    blocked_source: None,
                    blocked_recovery_hint: None,
                },
            );
            store.persist_queue(conn, &queue)?;
            store.persist_state_map(conn, &states)?;
            Ok(ReviewEnqueueOutcome::Inserted)
        })
    }

    /// Atomically claim the oldest eligible `Queued` entry (its
    /// `next_attempt_at` elapsed or `None`). The claim file is
    /// created first with `O_CREAT | O_EXCL` under
    /// `review-claims/`, then the entry is marked `InProgress` with
    /// `last_run_id` set. If the queue rewrite fails the claim file
    /// is removed so the entry can be re-claimed. A claim file
    /// already present for a still-`Queued` entry is crash residue
    /// (the exclusive section excludes a live peer mid-claim): it
    /// is removed and the claim retried once, never skipped
    /// silently. Returns `None` when no eligible entry exists.
    pub fn acquire_next_review(
        &self,
        run_id: &str,
        pid: u32,
        now: DateTime<Utc>,
    ) -> CaduceusResult<Option<ClaimedReview>> {
        if run_id.is_empty() || run_id.len() > 64 {
            return Err(CaduceusError::Queue {
                context: "review-claim",
                stderr: format!(
                    "invalid run_id: must be non-empty and at most 64 bytes (got {})",
                    run_id.len()
                ),
            });
        }
        self.with_exclusive(|store, conn| {
            let mut queue = store.load_queue(conn)?;
            let mut eligible: Vec<(String, ReviewQueueEntry)> = queue
                .entries
                .iter()
                .filter(|(_, e)| e.phase == ReviewPhase::Queued)
                .filter(|(_, e)| match e.next_attempt_at {
                    Some(backoff) => backoff <= now,
                    None => true,
                })
                .map(|(k, e)| (k.clone(), e.clone()))
                .collect();
            eligible.sort_by(|a, b| {
                a.1.queued_at
                    .cmp(&b.1.queued_at)
                    .then_with(|| a.0.cmp(&b.0))
            });

            for (key, mut entry) in eligible {
                let digest = super::review_claim_digest(&key);
                let claim_path = store.claims_dir.join(format!("{digest}.claim"));
                // `O_EXCL` create, with one orphan recovery: a
                // pre-existing claim file here is residue from a
                // crash between claim sync and the queue rewrite
                // below (this section is exclusive, so no live
                // peer can own it). Remove it and retry once;
                // a second collision means a writer outside the
                // section is racing us, so move on.
                let mut claim_file_opt: Option<std::fs::File> = None;
                let mut recovered_orphan = false;
                for _ in 0..2 {
                    match OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .open(&claim_path)
                    {
                        Ok(f) => {
                            claim_file_opt = Some(f);
                            break;
                        }
                        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                            if recovered_orphan {
                                break;
                            }
                            recovered_orphan = true;
                            tracing::warn!(
                                path = %claim_path.display(),
                                key = %key,
                                "removing orphan review claim for still-queued entry"
                            );
                            match fs::remove_file(&claim_path) {
                                Ok(()) => {
                                    if let Err(sync_err) = sync_dir(&store.claims_dir) {
                                        tracing::debug!(error = %sync_err, "review claim dir sync");
                                    }
                                }
                                Err(rm_err) if rm_err.kind() == std::io::ErrorKind::NotFound => {}
                                Err(rm_err) => return Err(rm_err.into()),
                            }
                        }
                        Err(err) => return Err(err.into()),
                    }
                }
                let Some(claim_file) = claim_file_opt else {
                    continue;
                };
                let body = ReviewClaimFileBody {
                    version: REVIEW_CLAIM_FILE_VERSION,
                    target: entry.target.clone(),
                    run_id: run_id.to_string(),
                    pid,
                    process_start_identity: process_start_identity(&store.state_dir, pid),
                    started_at: now,
                    worktree_path: None,
                };
                let body_text = match serde_json::to_string(&body) {
                    Ok(text) => text,
                    Err(err) => {
                        let _ = fs::remove_file(&claim_path);
                        return Err(CaduceusError::Queue {
                            context: "review-claim",
                            stderr: format!("serialize claim: {err}"),
                        });
                    }
                };
                if let Err(err) = write_and_sync_claim(&claim_file, body_text.as_bytes()) {
                    let _ = fs::remove_file(&claim_path);
                    return Err(err);
                }
                if let Err(err) = sync_dir(&store.claims_dir) {
                    tracing::debug!(error = %err, "review claim dir sync");
                }

                entry.phase = ReviewPhase::InProgress;
                entry.last_run_id = Some(run_id.to_string());
                entry.updated_at = now;
                queue.entries.insert(key.clone(), entry.clone());
                if let Err(err) = store.persist_queue(conn, &queue) {
                    // Roll back the claim file so the entry can be
                    // re-claimed on the next tick.
                    if let Err(rm_err) = fs::remove_file(&claim_path) {
                        tracing::warn!(
                            error = %rm_err,
                            path = %claim_path.display(),
                            "review claim rollback after persist failure failed"
                        );
                    }
                    return Err(err);
                }
                return Ok(Some(ClaimedReview {
                    entry,
                    claim: ReviewClaimToken::new(
                        store.claims_dir.clone(),
                        digest,
                        run_id.to_string(),
                    ),
                }));
            }
            Ok(None)
        })
    }

    /// Terminal transition for a successful review run: the entry
    /// moves to `Done`.
    pub fn complete_review(&self, claim: ReviewClaimToken) -> CaduceusResult<()> {
        self.terminal_review(claim, ReviewPhase::Done, None)
    }

    /// Retry-or-fail terminal transition, mirroring the issue
    /// queue's `retry_or_fail`: `attempts += 1`; `attempts >= budget`
    /// moves to `Failed`, otherwise back to `Queued` with
    /// `next_attempt_at = now + 300s`. Returns the new phase.
    pub fn retry_or_fail_review(
        &self,
        claim: ReviewClaimToken,
        error: &str,
        budget: u32,
    ) -> CaduceusResult<ReviewPhase> {
        if budget == 0 {
            return Err(CaduceusError::Config(
                "retry_or_fail_review budget must be > 0".to_string(),
            ));
        }
        self.with_exclusive(|store, conn| {
            let mut queue = store.load_queue(conn)?;
            let entry = review_entry_for_claim(&mut queue, &claim)?;
            entry.attempts = entry.attempts.saturating_add(1);
            entry.last_error = Some(error.to_string());
            entry.last_run_id = None;
            let phase = if entry.attempts >= budget {
                entry.phase = ReviewPhase::Failed;
                entry.next_attempt_at = None;
                entry.phase
            } else {
                entry.phase = ReviewPhase::Queued;
                entry.next_attempt_at = Some(Utc::now() + chrono::Duration::seconds(300));
                entry.phase
            };
            entry.updated_at = Utc::now();
            store.persist_queue(conn, &queue)?;
            unlink_review_claim_best_effort(&store.claims_dir, &claim);
            Ok(phase)
        })
    }

    /// Operator-driven skip: the entry moves to `Skipped` and the
    /// reason is recorded on it (overwriting any prior `last_error`).
    pub fn skip_review(&self, claim: ReviewClaimToken, reason: &str) -> CaduceusResult<()> {
        self.terminal_review(claim, ReviewPhase::Skipped, Some(reason))
    }

    /// Re-queue for non-attempt-counted reasons, mirroring the issue
    /// queue's `requeue_infrastructure`: rate-limit observations,
    /// GitHub/git transport failures, local I/O, operator-cancel.
    /// Does NOT increment `attempts`; sets `next_attempt_at` to the
    /// supplied timestamp (Infrastructure row). Releases
    /// the claim.
    pub fn requeue_infrastructure_review(
        &self,
        claim: ReviewClaimToken,
        error: &str,
        not_before: DateTime<Utc>,
    ) -> CaduceusResult<()> {
        self.with_exclusive(|store, conn| {
            let mut queue = store.load_queue(conn)?;
            let entry = review_entry_for_claim(&mut queue, &claim)?;
            entry.phase = ReviewPhase::Queued;
            entry.last_error = Some(error.to_string());
            entry.last_run_id = None;
            entry.next_attempt_at = Some(not_before);
            entry.updated_at = Utc::now();
            store.persist_queue(conn, &queue)?;
            unlink_review_claim_best_effort(&store.claims_dir, &claim);
            Ok(())
        })
    }

    /// Terminal NeedsAttention transition (mutation violation):
    /// phase → `NeedsAttention` with block metadata;
    /// `attempts` is NOT incremented (retry cannot fix a contract
    /// violation); the claim is released. The caller
    /// (`finish_mutation_violation`) must NOT tear down the
    /// review worktree on this route — the hint points at it as
    /// forensic evidence.
    pub fn route_review_to_needs_attention(
        &self,
        claim: ReviewClaimToken,
        error: &str,
        source: &str,
        recovery_hint: &str,
    ) -> CaduceusResult<()> {
        self.with_exclusive(|store, conn| {
            let mut queue = store.load_queue(conn)?;
            let entry = review_entry_for_claim(&mut queue, &claim)?;
            entry.phase = ReviewPhase::NeedsAttention;
            entry.last_error = Some(error.to_string());
            entry.blocked_source = Some(source.to_string());
            entry.blocked_recovery_hint = Some(recovery_hint.to_string());
            entry.last_run_id = None;
            entry.next_attempt_at = None;
            entry.updated_at = Utc::now();
            store.persist_queue(conn, &queue)?;
            unlink_review_claim_best_effort(&store.claims_dir, &claim);
            Ok(())
        })
    }

    fn terminal_review(
        &self,
        claim: ReviewClaimToken,
        phase: ReviewPhase,
        reason: Option<&str>,
    ) -> CaduceusResult<()> {
        self.with_exclusive(|store, conn| {
            let mut queue = store.load_queue(conn)?;
            let entry = review_entry_for_claim(&mut queue, &claim)?;
            entry.phase = phase;
            entry.last_error = reason.map(|r| r.to_string());
            entry.last_run_id = None;
            entry.next_attempt_at = None;
            entry.updated_at = Utc::now();
            store.persist_queue(conn, &queue)?;
            unlink_review_claim_best_effort(&store.claims_dir, &claim);
            Ok(())
        })
    }

    // review state

    /// Upsert the per-`(repo, pr)` state row. CAS guard:
    /// rejects the write when `state.review_generation` is LOWER than
    /// the stored generation — an older generation may append history
    /// but never regress the current pointer.
    pub fn save_review_state(&self, state: &ReviewState) -> CaduceusResult<()> {
        validated_review_state(state)?;
        self.with_exclusive(|store, conn| {
            let mut states = store.load_state_map(conn)?;
            let key = review_state_key(&state.repository, state.pull_request);
            if let Some(existing) = states.states.get(&key) {
                if state.review_generation < existing.review_generation {
                    return Err(CaduceusError::StateCorrupt {
                        path: PathBuf::from("<review-state>"),
                        message: format!(
                            "review_generation regression for {key}: stored {}, incoming {}",
                            existing.review_generation, state.review_generation
                        ),
                    });
                }
            }
            states.states.insert(key, state.clone());
            store.persist_state_map(conn, &states)
        })
    }

    /// Atomically claim a publication transition if the persisted row
    /// still matches `expected`'s generation, non-`Published` state,
    /// and attempt count. Returns `Ok(true)` when `claimed` won the
    /// CAS, or `Ok(false)` on any mismatch or missing row.
    pub fn claim_publication_cas(
        &self,
        expected: &ReviewState,
        claimed: &ReviewState,
    ) -> CaduceusResult<bool> {
        validated_review_state(claimed)?;
        self.with_exclusive(|store, conn| {
            let mut states = store.load_state_map(conn)?;
            let key = review_state_key(&claimed.repository, claimed.pull_request);
            let Some(existing) = states.states.get(&key) else {
                return Ok(false);
            };
            if existing.review_generation != expected.review_generation
                || claimed.review_generation != expected.review_generation
                || existing.publication_state == crate::review::PublicationState::Published
                || existing.publication_state != expected.publication_state
                || existing.publication_attempt_count != expected.publication_attempt_count
            {
                return Ok(false);
            }
            states.states.insert(key, claimed.clone());
            store.persist_state_map(conn, &states)?;
            Ok(true)
        })
    }

    /// Read the per-`(repo, pr)` state row, if any.
    pub fn review_state(
        &self,
        repo: &RepositoryId,
        pr: u64,
    ) -> CaduceusResult<Option<ReviewState>> {
        self.with_shared(|store, conn| {
            let states = store.load_state_map(conn)?;
            Ok(states.states.get(&review_state_key(repo, pr)).cloned())
        })
    }

    /// Finalizations due for publication:
    /// completed runs (history rows) whose generation is still CURRENT
    /// for their `(repo, pr)` and whose state row is not yet finalized
    /// (`publication_state != Published`). Each due entry carries the
    /// completing run's generation (the stale-publication guard input)
    /// and head SHA (the history-row lookup key).
    ///
    /// The scan is history-driven by design: the durable result exists
    /// BEFORE any publication attempt, so the finalizer can
    /// never be asked to publish a run that was never persisted. A row
    /// whose generation was superseded is skipped here — the newer
    /// generation owns the presentation; the older run stays
    /// in history only. `retry_or_fail_review` failures (execution
    /// retries) have no history row and never appear.
    ///
    /// Ordered oldest-first for deterministic tick behaviour.
    pub fn due_finalizations(
        &self,
    ) -> CaduceusResult<Vec<crate::review::finalize::DueFinalization>> {
        self.with_shared(|store, conn| {
            let history = store.load_history(conn)?;
            let states = store.load_state_map(conn)?;
            let mut due = Vec::new();
            for row in &history.rows {
                let key = review_state_key(&row.repository, row.pull_request);
                let Some(state) = states.states.get(&key) else {
                    continue;
                };
                if state.publication_state == crate::review::PublicationState::Published {
                    continue;
                }
                if row.review_generation != state.review_generation {
                    // Superseded generation: suppressed by the guard at
                    // finalize time; the poll never routes it.
                    continue;
                }
                due.push(crate::review::finalize::DueFinalization {
                    repository: row.repository.clone(),
                    pull_request: row.pull_request,
                    run_generation: row.review_generation,
                    head_sha: row.head_sha.clone(),
                });
            }
            Ok(due)
        })
    }

    /// Check-lane entries due for a scan pass: published rows
    /// whose check lane is mid-flight (Queued/Running, intent
    /// bound to the current generation, retry debt elapsed),
    /// plus Validation-abandoned rows carrying a run id (zombie
    /// recovery — a rejected complete leaves the upstream run
    /// live; zombie recovery). Read-only scan over the
    /// state map; deterministic `(repo, pr)` order.
    pub fn due_check_publications(
        &self,
        now: chrono::DateTime<chrono::Utc>,
    ) -> CaduceusResult<Vec<crate::review::finalize::DueCheckPublication>> {
        self.with_shared(|store, conn| {
            let states = store.load_state_map(conn)?;
            let mut due = Vec::new();
            for state in states.states.values() {
                if state.publication_state != crate::review::PublicationState::Published {
                    continue;
                }
                if state.check_review_generation != Some(state.review_generation) {
                    continue;
                }
                match state.check_state {
                    crate::review::CheckState::Queued | crate::review::CheckState::Running => {
                        if state
                            .check_next_attempt_at
                            .map(|t| t > now)
                            .unwrap_or(false)
                        {
                            continue;
                        }
                        let Some(head_sha) = &state.check_head_sha else {
                            continue;
                        };
                        due.push(crate::review::finalize::DueCheckPublication {
                            repository: state.repository.clone(),
                            pull_request: state.pull_request,
                            head_sha: head_sha.clone(),
                            generation: state.review_generation,
                            check_run_id: state.check_run_id,
                            zombie_recovery: false,
                        });
                    }
                    crate::review::CheckState::Abandoned
                        if state.check_run_id.is_some()
                            && state.check_last_error_class
                                == Some(crate::review::CheckLaneErrorClass::Validation) =>
                    {
                        // Retry debt (zombie deferral) gates like
                        // the Queued/Running arm above.
                        if state
                            .check_next_attempt_at
                            .map(|t| t > now)
                            .unwrap_or(false)
                        {
                            continue;
                        }
                        due.push(crate::review::finalize::DueCheckPublication {
                            repository: state.repository.clone(),
                            pull_request: state.pull_request,
                            head_sha: state.check_head_sha.clone().unwrap_or_default(),
                            generation: state.review_generation,
                            check_run_id: state.check_run_id,
                            zombie_recovery: true,
                        });
                    }
                    _ => {}
                }
            }
            due.sort_by(|a, b| {
                a.repository
                    .full_name()
                    .cmp(&b.repository.full_name())
                    .then(a.pull_request.cmp(&b.pull_request))
            });
            Ok(due)
        })
    }

    /// Every persisted state row, in deterministic key order
    /// (startup sweep input).
    pub fn all_review_states(&self) -> CaduceusResult<Vec<crate::review::ReviewState>> {
        self.with_shared(|store, conn| {
            let states = store.load_state_map(conn)?;
            Ok(states.states.into_values().collect())
        })
    }

    /// Unpublished rows awaiting reconciliation: every state row not
    /// yet `Published` that has a durable completion in its current
    /// generation, joined with that generation's newest history row
    /// (head SHA + completion instant). Rows without a completion
    /// publish nothing and are omitted, mirroring the history-driven
    /// due scan. Ordered by `(repo, pr)` key for determinism.
    pub fn pending_publications(
        &self,
    ) -> CaduceusResult<Vec<crate::review::finalize::PendingPublication>> {
        self.with_shared(|store, conn| {
            let history = store.load_history(conn)?;
            let states = store.load_state_map(conn)?;
            let mut newest: std::collections::BTreeMap<(String, u64), &ReviewHistoryRow> =
                std::collections::BTreeMap::new();
            for row in &history.rows {
                let key = (
                    review_state_key(&row.repository, row.pull_request),
                    row.review_generation,
                );
                match newest.get(&key) {
                    Some(current) if current.completed_at > row.completed_at => {}
                    _ => {
                        newest.insert(key, row);
                    }
                }
            }
            let mut pending = Vec::new();
            for (key, state) in &states.states {
                if state.publication_state == crate::review::PublicationState::Published {
                    continue;
                }
                let Some(row) = newest.get(&(key.clone(), state.review_generation)) else {
                    continue;
                };
                pending.push(crate::review::finalize::PendingPublication {
                    state: state.clone(),
                    head_sha: row.head_sha.clone(),
                    completed_at: row.completed_at,
                    verdict: crate::review::parse_review_result_any(&row.result_json)
                        .ok()
                        .and_then(|result| result.review)
                        .map(|review| review.verdict),
                });
            }
            Ok(pending)
        })
    }

    // same-SHA dedup

    /// True when the exact `(repo, pr, head_sha)` is already
    /// completed (`ReviewState.last_reviewed_head_sha == Some(sha)`),
    /// active (`Queued`/`InProgress`) in the review queue, or
    /// `Done` / terminal (`Failed`/`NeedsAttention`/`Skipped`)
    /// there. A read path over the existing stores — NOT a
    /// uniqueness constraint anywhere; history is never consulted.
    pub fn is_active_or_reviewed(&self, target: &ReviewTarget) -> CaduceusResult<bool> {
        crate::review::validate_review_target(target)?;
        self.with_shared(|store, conn| {
            let key = review_queue_key(target);
            let queue = store.load_queue(conn)?;
            if let Some(entry) = queue.entries.get(&key) {
                if entry.phase.is_active()
                    || entry.phase.is_terminal()
                    || entry.phase == ReviewPhase::Done
                {
                    return Ok(true);
                }
            }
            let states = store.load_state_map(conn)?;
            let state = states
                .states
                .get(&review_state_key(&target.repository, target.pull_request));
            Ok(state
                .map(|s| {
                    s.last_reviewed_head_sha
                        .as_deref()
                        .map(|sha| sha == target.head_sha)
                        .unwrap_or(false)
                })
                .unwrap_or(false))
        })
    }

    // operator mutations (CLI parity with queue)

    /// Operator recovery: move a terminal review
    /// (`Failed` | `Skipped` | `NeedsAttention`) back to `Queued`
    /// without bumping `review_generation` and without touching
    /// publication state. Mirrors the former issue store's `reset_entry`.
    ///
    /// Refuses non-terminal phases and an active claim file. Exactly
    /// one queue entry must match `(repo, pr)`.
    pub fn reset_review(&self, repo: &RepositoryId, pr: u64) -> CaduceusResult<ReviewResetOutcome> {
        self.with_exclusive(|store, conn| {
            let mut queue = store.load_queue(conn)?;
            let (key, entry) = find_unique_entry_mut(&mut queue, repo, pr, "reset")?;
            match entry.phase {
                ReviewPhase::Failed | ReviewPhase::Skipped | ReviewPhase::NeedsAttention => {}
                other => {
                    return Err(CaduceusError::Queue {
                        context: "reset",
                        stderr: format!(
                            "refusing to reset entry {key}: phase is {:?}, must be Failed, Skipped, or NeedsAttention",
                            other
                        ),
                    });
                }
            }
            refuse_active_claim(store, &key, "reset")?;
            let previous_phase = entry.phase.as_str().to_string();
            let review_generation = entry.review_generation;
            entry.phase = ReviewPhase::Queued;
            entry.attempts = 0;
            entry.last_error = None;
            entry.last_run_id = None;
            entry.next_attempt_at = None;
            entry.blocked_source = None;
            entry.blocked_recovery_hint = None;
            entry.updated_at = Utc::now();
            store.persist_queue(conn, &queue)?;
            Ok(ReviewResetOutcome {
                key,
                previous_phase,
                review_generation,
            })
        })
    }

    /// Operator reprocess: bump `review_generation`, re-arm
    /// publication atomically (same block as re-admission), and move a
    /// terminal entry (`Failed` | `Skipped` | `NeedsAttention` | `Done`)
    /// back to `Queued`. Refuses `Queued` / `InProgress` and an active
    /// claim file. Exactly one queue entry must match `(repo, pr)`.
    pub fn reprocess_review(
        &self,
        repo: &RepositoryId,
        pr: u64,
    ) -> CaduceusResult<ReviewReprocessOutcome> {
        self.with_exclusive(|store, conn| {
            let mut queue = store.load_queue(conn)?;
            let mut states = store.load_state_map(conn)?;
            let (key, entry) = find_unique_entry_mut(&mut queue, repo, pr, "reprocess")?;
            if entry.phase.is_active() {
                return Err(CaduceusError::Queue {
                    context: "reprocess",
                    stderr: format!(
                        "refusing to reprocess entry {key}: phase is {:?}; only terminal phases can be reprocessed",
                        entry.phase
                    ),
                });
            }
            refuse_active_claim(store, &key, "reprocess")?;

            let state_key = review_state_key(repo, pr);
            let state_gen = states
                .states
                .get(&state_key)
                .map(|s| s.review_generation)
                .unwrap_or(0);
            // Defensive: bump from the max of entry and state
            // generations so a drifted store cannot regress the entry
            // generation (and so dry-run prediction that uses the same
            // max always matches live).
            let previous_generation = entry.review_generation.max(state_gen);
            let new_generation = previous_generation.saturating_add(1);
            match states.states.get_mut(&state_key) {
                Some(existing_state) => {
                    existing_state.review_generation = new_generation;
                    existing_state.publication_state = crate::review::PublicationState::Pending;
                    existing_state.publication_attempt_count = 0;
                    existing_state.next_publish_at = None;
                    existing_state.last_publish_error = None;
                    // Check lane resets with the bump (see the
                    // enqueue site): the scan supersedes the
                    // predecessor live run from history before
                    // the successor POST.
                    crate::review::CheckFields::reset_for_generation(new_generation)
                        .apply_to(existing_state);
                }
                None => {
                    // No sidecar yet: create a fresh Pending state row
                    // so generation stays aligned across both stores.
                    let mut fresh =
                        ReviewState::new(entry.target.repository.clone(), pr, new_generation);
                    fresh.publication_state = crate::review::PublicationState::Pending;
                    states.states.insert(state_key, fresh);
                }
            };

            entry.phase = ReviewPhase::Queued;
            entry.attempts = 0;
            entry.last_error = None;
            entry.last_run_id = None;
            entry.next_attempt_at = None;
            entry.blocked_source = None;
            entry.blocked_recovery_hint = None;
            entry.review_generation = new_generation;
            entry.updated_at = Utc::now();

            store.persist_queue(conn, &queue)?;
            store.persist_state_map(conn, &states)?;
            Ok(ReviewReprocessOutcome {
                key,
                previous_generation,
                new_generation,
            })
        })
    }

    /// Operator remove: drop every queue entry for `(repo, pr)` and
    /// the per-PR [`ReviewState`] sidecar. History rows are retained
    /// (audit trail). Refuses `InProgress` by default; `--force`
    /// relaxes the phase guard only. An active claim file is always
    /// refused. After removal the PR is eligible again on the next
    /// discovery pass (`is_active_or_reviewed` no longer sees state).
    ///
    /// The sidecar drops first: on JSON the two renames cannot be
    /// atomic together, and entries-first would leave an orphan
    /// sidecar that blocks re-admission with no entry left to
    /// remove. A crash after the sidecar delete leaves the
    /// entries in place, so a retried remove completes. An orphan
    /// sidecar with no matching entry (older crash shape) is
    /// likewise dropped instead of erroring.
    pub fn remove_review(
        &self,
        repo: &RepositoryId,
        pr: u64,
        force: bool,
    ) -> CaduceusResult<ReviewRemoveOutcome> {
        self.with_exclusive(|store, conn| {
            let mut queue = store.load_queue(conn)?;
            let matching_keys: Vec<String> = queue
                .entries
                .iter()
                .filter(|(_, entry)| entry_matches_pr(entry, repo, pr))
                .map(|(key, _)| key.clone())
                .collect();
            let state_key = review_state_key(repo, pr);
            if matching_keys.is_empty() {
                // Orphan sidecar (crash between the old
                // entries-first renames): drop it so re-admission
                // is not blocked by state with no entry to remove.
                let mut states = store.load_state_map(conn)?;
                if states.states.remove(&state_key).is_none() {
                    return Err(CaduceusError::Queue {
                        context: "remove",
                        stderr: format!("no entry for {}#{pr}", display_repo(repo)),
                    });
                }
                drop_state_row(store, conn, &mut states, repo, pr, &state_key)?;
                return Ok(ReviewRemoveOutcome {
                    key: format!("{}#{pr}", display_repo(repo)),
                    phase: "orphan_state".to_string(),
                    dropped_state: true,
                    removed_queue_keys: Vec::new(),
                });
            }

            // Phase + claim guards over every matching entry before
            // any mutation. `--force` relaxes ONLY the phase guard.
            for key in &matching_keys {
                let phase = queue.entries.get(key).map(|e| e.phase).expect("key present");
                if !force && phase == ReviewPhase::InProgress {
                    return Err(CaduceusError::Queue {
                        context: "remove",
                        stderr: format!(
                            "refusing to remove entry {key}: phase is {:?}; use --force to override",
                            phase
                        ),
                    });
                }
                refuse_active_claim(store, key, "remove")?;
            }

            let primary_key = matching_keys[0].clone();
            let phase = queue
                .entries
                .get(&primary_key)
                .map(|e| e.phase.as_str().to_string())
                .expect("primary present");

            // Sidecar first (see the method doc): a crash here
            // leaves the entries in place for a retried remove.
            let mut states = store.load_state_map(conn)?;
            let dropped_state = states.states.remove(&state_key).is_some();
            if dropped_state {
                drop_state_row(store, conn, &mut states, repo, pr, &state_key)?;
            }

            for key in &matching_keys {
                queue.entries.remove(key);
            }
            store.persist_queue(conn, &queue)?;

            Ok(ReviewRemoveOutcome {
                key: format!("{}#{pr}", display_repo(repo)),
                phase,
                dropped_state,
                removed_queue_keys: matching_keys,
            })
        })
    }

    // review history

    /// Append one completed run. Rejects a duplicate
    /// `review_run_id`: an idempotent re-append of the SAME run is an
    /// error, not a dedup — the caller retried a completed
    /// finalization and must not double-write (resume is
    /// idempotent via `sticky_comment_id`, not via history re-append).
    pub fn append_history(&self, row: ReviewHistoryRow) -> CaduceusResult<()> {
        validate_history_row(&row)?;
        self.with_exclusive(|store, conn| match conn {
            // SQLite appends exactly one row (indexed PK conflict
            // is the duplicate check); the JSON legacy leg keeps
            // its load-push-rewrite shape.
            ReviewConn::Sqlite(conn) => append_history_sqlite(conn, &row),
            ReviewConn::Json => {
                let mut history = store.load_history(conn)?;
                if history
                    .rows
                    .iter()
                    .any(|r| r.review_run_id == row.review_run_id)
                {
                    return Err(duplicate_history_error(&row.review_run_id));
                }
                history.rows.push(row);
                store.persist_history(conn, &history)
            }
        })
    }

    /// Rows for one `(repo, pr)`, oldest first (append order).
    pub fn history_for_pull_request(
        &self,
        repo: &RepositoryId,
        pr: u64,
    ) -> CaduceusResult<Vec<ReviewHistoryRow>> {
        let owner = repo.owner.to_lowercase();
        let name = repo.repo.to_lowercase();
        self.with_shared(|store, conn| match conn {
            ReviewConn::Sqlite(conn) => store.query_history_sqlite(
                conn,
                "SELECT review_run_id, owner, repo, pull_request, head_sha,
                        review_generation, completed_at, result_json
                 FROM review_history
                 WHERE owner = ?1 AND repo = ?2 AND pull_request = ?3
                 ORDER BY rowid ASC",
                rusqlite::params![owner, name, pr as i64],
            ),
            ReviewConn::Json => {
                let history = store.load_history(conn)?;
                Ok(history
                    .rows
                    .into_iter()
                    .filter(|r| {
                        r.repository.owner.to_lowercase() == owner
                            && r.repository.repo.to_lowercase() == name
                            && r.pull_request == pr
                    })
                    .collect())
            }
        })
    }

    /// Rows for one `(repo, pr, head_sha)` — MAY be more than one
    /// (append-only identity is the run id, not the tuple).
    pub fn history_for_head_sha(
        &self,
        repo: &RepositoryId,
        pr: u64,
        head_sha: &str,
    ) -> CaduceusResult<Vec<ReviewHistoryRow>> {
        let owner = repo.owner.to_lowercase();
        let name = repo.repo.to_lowercase();
        self.with_shared(|store, conn| match conn {
            ReviewConn::Sqlite(conn) => store.query_history_sqlite(
                conn,
                "SELECT review_run_id, owner, repo, pull_request, head_sha,
                        review_generation, completed_at, result_json
                 FROM review_history
                 WHERE owner = ?1 AND repo = ?2 AND pull_request = ?3
                   AND head_sha = ?4
                 ORDER BY rowid ASC",
                rusqlite::params![owner, name, pr as i64, head_sha],
            ),
            ReviewConn::Json => {
                let history = store.load_history(conn)?;
                Ok(history
                    .rows
                    .into_iter()
                    .filter(|r| {
                        r.repository.owner.to_lowercase() == owner
                            && r.repository.repo.to_lowercase() == name
                            && r.pull_request == pr
                            && r.head_sha == head_sha
                    })
                    .collect())
            }
        })
    }

    /// All rows for one repository (append order).
    #[doc(hidden)]
    pub fn history_for_repository(
        &self,
        repo: &RepositoryId,
    ) -> CaduceusResult<Vec<ReviewHistoryRow>> {
        let owner = repo.owner.to_lowercase();
        let name = repo.repo.to_lowercase();
        self.with_shared(|store, conn| match conn {
            ReviewConn::Sqlite(conn) => store.query_history_sqlite(
                conn,
                "SELECT review_run_id, owner, repo, pull_request, head_sha,
                        review_generation, completed_at, result_json
                 FROM review_history
                 WHERE owner = ?1 AND repo = ?2
                 ORDER BY rowid ASC",
                rusqlite::params![owner, name],
            ),
            ReviewConn::Json => {
                let history = store.load_history(conn)?;
                Ok(history
                    .rows
                    .into_iter()
                    .filter(|r| {
                        r.repository.owner.to_lowercase() == owner
                            && r.repository.repo.to_lowercase() == name
                    })
                    .collect())
            }
        })
    }

    // lock helpers

    /// Shared-section read. JSON takes a shared `review.lock` flock;
    /// SQLite opens a fresh connection (WAL allows concurrent
    /// readers).
    fn with_shared<R>(
        &self,
        op: impl FnOnce(&Self, &ReviewConn) -> CaduceusResult<R>,
    ) -> CaduceusResult<R> {
        match &self.backend {
            ReviewStoreBackend::Json => {
                let lock_path = self.state_dir.join(REVIEW_LOCK_FILENAME);
                let lock_file = OpenOptions::new()
                    .read(true)
                    .write(true)
                    .create(true)
                    .truncate(false)
                    .open(&lock_path)?;
                lock_file.lock_shared().map_err(into_lock_error)?;
                let result = op(self, &ReviewConn::Json);
                if let Err(err) = lock_file.unlock() {
                    tracing::debug!(
                        error = %scrub(&format!("{err:?}")),
                        "review shared unlock"
                    );
                }
                result
            }
            ReviewStoreBackend::Sqlite => {
                let conn = crate::state::store::open_in(&self.state_dir)?;
                op(self, &ReviewConn::Sqlite(&conn))
            }
        }
    }

    /// Exclusive section: JSON takes the `review.lock` flock; SQLite
    /// opens one connection and wraps the operation in a single
    /// `BEGIN IMMEDIATE` transaction. The connection handle is passed
    /// to the operation so every load/persist inside it joins the
    /// same transaction.
    fn with_exclusive<R>(
        &self,
        op: impl FnOnce(&Self, &ReviewConn) -> CaduceusResult<R>,
    ) -> CaduceusResult<R> {
        match &self.backend {
            ReviewStoreBackend::Json => {
                let lock_path = self.state_dir.join(REVIEW_LOCK_FILENAME);
                let file = OpenOptions::new()
                    .read(true)
                    .write(true)
                    .create(true)
                    .truncate(false)
                    .open(&lock_path)?;
                file.lock_exclusive().map_err(into_lock_error)?;
                let result = op(self, &ReviewConn::Json);
                if let Err(err) = file.unlock() {
                    tracing::debug!(
                        error = %scrub(&format!("{err:?}")),
                        "review exclusive unlock"
                    );
                }
                result
            }
            ReviewStoreBackend::Sqlite => {
                let conn = crate::state::store::open_in(&self.state_dir)?;
                conn.execute("BEGIN IMMEDIATE", [])
                    .map_err(|e| CaduceusError::StateCorrupt {
                        path: self.state_dir.join(crate::state::store::DB_FILENAME),
                        message: format!("cannot begin review IMMEDIATE transaction: {e}"),
                    })?;
                let result = op(self, &ReviewConn::Sqlite(&conn));
                match &result {
                    Ok(_) => {
                        if let Err(e) = conn.execute("COMMIT", []) {
                            return Err(CaduceusError::StateCorrupt {
                                path: self.state_dir.join(crate::state::store::DB_FILENAME),
                                message: format!("cannot commit review transaction: {e}"),
                            });
                        }
                        result
                    }
                    Err(_) => {
                        let _ = conn.execute("ROLLBACK", []);
                        result
                    }
                }
            }
        }
    }

    // persist helpers

    fn persist_queue(&self, conn: &ReviewConn, queue: &ReviewQueueState) -> CaduceusResult<()> {
        match conn {
            ReviewConn::Json => {
                let path = self.state_dir.join(REVIEW_QUEUE_FILENAME);
                let body = serialize_review_queue_state(queue)?;
                atomic_write(&path, body.as_bytes())?;
                sync_dir(&self.state_dir)
            }
            ReviewConn::Sqlite(conn) => persist_queue_sqlite(conn, queue),
        }
    }

    fn persist_state_map(&self, conn: &ReviewConn, states: &ReviewStateMap) -> CaduceusResult<()> {
        match conn {
            ReviewConn::Json => {
                let path = self.state_dir.join(REVIEW_STATE_FILENAME);
                let body = serialize_review_state_map(states)?;
                atomic_write(&path, body.as_bytes())?;
                sync_dir(&self.state_dir)
            }
            ReviewConn::Sqlite(conn) => persist_state_map_sqlite(conn, states),
        }
    }

    fn persist_history(
        &self,
        conn: &ReviewConn,
        history: &ReviewHistoryFile,
    ) -> CaduceusResult<()> {
        match conn {
            ReviewConn::Json => {
                let path = self.state_dir.join(REVIEW_HISTORY_FILENAME);
                let body = serialize_review_history(history)?;
                atomic_write(&path, body.as_bytes())?;
                sync_dir(&self.state_dir)
            }
            ReviewConn::Sqlite(conn) => persist_history_sqlite(conn, history),
        }
    }

    fn persist_ci_rejections(
        &self,
        conn: &ReviewConn,
        file: &CiRejectionFile,
    ) -> CaduceusResult<()> {
        match conn {
            ReviewConn::Json => {
                let path = self.state_dir.join(REVIEW_CI_REJECTIONS_FILENAME);
                let body = serialize_review_ci_rejections(file)?;
                atomic_write(&path, body.as_bytes())?;
                sync_dir(&self.state_dir)
            }
            ReviewConn::Sqlite(conn) => persist_ci_rejections_sqlite(conn, file),
        }
    }
}

// Persist a removed per-PR sidecar: JSON rewrites the map
// without the key; SQLite deletes the row explicitly because
// its persist is upsert-only.
fn drop_state_row(
    store: &ReviewStore,
    conn: &ReviewConn,
    states: &mut ReviewStateMap,
    repo: &RepositoryId,
    pr: u64,
    state_key: &str,
) -> CaduceusResult<()> {
    match conn {
        ReviewConn::Json => store.persist_state_map(conn, states),
        ReviewConn::Sqlite(sqlite) => {
            sqlite
                .execute(
                    "DELETE FROM review_state WHERE owner = ?1 AND repo = ?2 AND pull_request = ?3",
                    params![
                        repo.owner.to_lowercase(),
                        repo.repo.to_lowercase(),
                        pr as i64
                    ],
                )
                .map_err(|e| CaduceusError::StateCorrupt {
                    path: store.state_dir.join(crate::state::store::DB_FILENAME),
                    message: format!("cannot delete review state {state_key}: {e}"),
                })?;
            Ok(())
        }
    }
}

// Claim helpers

fn write_and_sync_claim(file: &std::fs::File, body: &[u8]) -> CaduceusResult<()> {
    use std::io::Write;
    let mut writer = file;
    writer.write_all(body)?;
    writer.sync_all()?;
    set_mode_0600(file)?;
    Ok(())
}

#[cfg(unix)]
fn set_mode_0600(file: &std::fs::File) -> CaduceusResult<()> {
    use std::os::unix::fs::PermissionsExt;
    let mut perms = file.metadata()?.permissions();
    perms.set_mode(0o600);
    file.set_permissions(perms)?;
    Ok(())
}

#[cfg(not(unix))]
fn set_mode_0600(_file: &std::fs::File) -> CaduceusResult<()> {
    Ok(())
}

/// The entry an in-progress claim refers to: phase must be
/// `InProgress`, the run ids must match, and the recomputed digest
/// must match the token (forged-token defence, mirroring
/// `matches_token`).
fn review_entry_for_claim<'a>(
    queue: &'a mut ReviewQueueState,
    claim: &ReviewClaimToken,
) -> CaduceusResult<&'a mut ReviewQueueEntry> {
    queue
        .entries
        .iter_mut()
        .find(|(key, entry)| {
            entry.phase == ReviewPhase::InProgress
                && entry.last_run_id.as_deref() == Some(claim.run_id())
                && super::review_claim_digest(key.as_str()) == *claim.digest()
        })
        .map(|(_, entry)| entry)
        .ok_or_else(|| review_claim_mismatch(claim))
}

fn review_claim_mismatch(claim: &ReviewClaimToken) -> CaduceusError {
    CaduceusError::Queue {
        context: "review-claim-terminal-mismatch",
        stderr: format!(
            "review claim token run_id {:?} digest {} does not match any in-progress review entry",
            claim.run_id(),
            claim.digest()
        ),
    }
}

fn unlink_review_claim_best_effort(claims_dir: &Path, claim: &ReviewClaimToken) {
    let path = claim.claim_path();
    match fs::remove_file(&path) {
        Ok(()) => {
            if let Err(err) = sync_dir(claims_dir) {
                tracing::debug!(error = %err, "review claim-dir sync");
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => {
            tracing::warn!(
                error = %err,
                path = %path.display(),
                "review claim unlink failed"
            );
        }
    }
}

/// Case-insensitive `(repo, pr)` match used by the review CLI mutations
/// and `show` (owner/repo are case-insensitive on GitHub).
fn entry_matches_pr(entry: &ReviewQueueEntry, repo: &RepositoryId, pr: u64) -> bool {
    entry.target.pull_request == pr
        && entry
            .target
            .repository
            .owner
            .eq_ignore_ascii_case(&repo.owner)
        && entry
            .target
            .repository
            .repo
            .eq_ignore_ascii_case(&repo.repo)
}

fn display_repo(repo: &RepositoryId) -> String {
    format!("{}/{}", repo.owner.to_lowercase(), repo.repo.to_lowercase())
}

/// Locate the single queue entry for `(repo, pr)`. Zero matches →
/// `no entry`; more than one (multi-SHA leftovers) → refuse so the
/// operator can `remove` or disambiguate rather than mutating the
/// wrong generation.
fn find_unique_entry_mut<'a>(
    queue: &'a mut ReviewQueueState,
    repo: &RepositoryId,
    pr: u64,
    context: &'static str,
) -> CaduceusResult<(String, &'a mut ReviewQueueEntry)> {
    let keys: Vec<String> = queue
        .entries
        .iter()
        .filter(|(_, entry)| entry_matches_pr(entry, repo, pr))
        .map(|(key, _)| key.clone())
        .collect();
    match keys.as_slice() {
        [] => Err(CaduceusError::Queue {
            context,
            stderr: format!("no entry for {}#{pr}", display_repo(repo)),
        }),
        [key] => {
            let key = key.clone();
            let entry = queue.entries.get_mut(&key).expect("key present");
            Ok((key, entry))
        }
        many => Err(CaduceusError::Queue {
            context,
            stderr: format!(
                "ambiguous {context} for {}#{pr}: {} queue entries ({}); remove extras or wait for a single terminal entry",
                display_repo(repo),
                many.len(),
                many.join(", ")
            ),
        }),
    }
}

/// Active claim files under `review-claims/` are never relaxable —
/// mirrors the issue-queue claim guard.
fn refuse_active_claim(
    store: &ReviewStore,
    key: &str,
    context: &'static str,
) -> CaduceusResult<()> {
    let digest = super::review_claim_digest(key);
    let claim_path = store.claims_dir.join(format!("{digest}.claim"));
    if claim_path.is_file() {
        return Err(CaduceusError::Queue {
            context,
            stderr: format!("refusing to {context} entry {key}: active claim file exists"),
        });
    }
    Ok(())
}

fn into_lock_error(err: std::io::Error) -> CaduceusError {
    CaduceusError::Io(err)
}

// JSON load helpers

fn read_utf8(path: &Path, what: &str) -> CaduceusResult<String> {
    let bytes = fs::read(path).map_err(|err| CaduceusError::StateCorrupt {
        path: path.to_path_buf(),
        message: format!("cannot read {what}: {err}"),
    })?;
    String::from_utf8(bytes).map_err(|err| CaduceusError::StateCorrupt {
        path: path.to_path_buf(),
        message: format!("{what} is not UTF-8: {err}"),
    })
}

pub(crate) fn load_queue_json(path: &Path) -> CaduceusResult<ReviewQueueState> {
    match fs::read(path) {
        Ok(_) => parse_review_queue_state(&read_utf8(path, "review queue file")?),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(ReviewQueueState::empty()),
        Err(err) => Err(err.into()),
    }
}

pub(crate) fn load_state_map_json(path: &Path) -> CaduceusResult<ReviewStateMap> {
    match fs::read(path) {
        Ok(_) => parse_review_state_map(&read_utf8(path, "review state file")?),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(ReviewStateMap::empty()),
        Err(err) => Err(err.into()),
    }
}

pub(crate) fn load_history_json(path: &Path) -> CaduceusResult<ReviewHistoryFile> {
    match fs::read(path) {
        Ok(_) => parse_review_history(&read_utf8(path, "review history file")?),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(ReviewHistoryFile::empty()),
        Err(err) => Err(err.into()),
    }
}

pub(crate) fn load_ci_rejections_json(path: &Path) -> CaduceusResult<CiRejectionFile> {
    match fs::read(path) {
        Ok(_) => parse_review_ci_rejections(&read_utf8(path, "review CI rejections file")?),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(CiRejectionFile::empty()),
        Err(err) => Err(err.into()),
    }
}

// SQLite row mapping

fn corrupt(path: &Path, message: String) -> CaduceusError {
    CaduceusError::StateCorrupt {
        path: path.to_path_buf(),
        message,
    }
}

fn corrupt_store(message: String) -> CaduceusError {
    CaduceusError::StateCorrupt {
        path: PathBuf::from("<review-store>"),
        message,
    }
}

fn parse_pr_u64(value: i64) -> CaduceusResult<u64> {
    u64::try_from(value).map_err(|_| corrupt_store(format!("negative pull_request value {value}")))
}

fn parse_generation(value: i64) -> CaduceusResult<u64> {
    if value < 0 {
        return Err(corrupt_store(format!("negative review_generation {value}")));
    }
    if value == 0 {
        return Err(corrupt_store("review_generation 0 is invalid".to_string()));
    }
    Ok(value as u64)
}

fn parse_attempt_count(value: i64, field: &str) -> CaduceusResult<u32> {
    u32::try_from(value).map_err(|_| corrupt_store(format!("negative {field} value {value}")))
}

fn repository_from_columns(owner: &str, repo: &str) -> RepositoryId {
    RepositoryId {
        owner: owner.to_string(),
        repo: repo.to_string(),
    }
}

fn parse_timestamp(value: String, field: &str, db_path: &Path) -> CaduceusResult<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(&value)
        .map(|dt| dt.with_timezone(&Utc))
        .map_err(|e| corrupt(db_path, format!("invalid {field} timestamp {value:?}: {e}")))
}

fn parse_optional_timestamp(
    value: Option<String>,
    field: &str,
    db_path: &Path,
) -> CaduceusResult<Option<DateTime<Utc>>> {
    match value {
        None => Ok(None),
        Some(v) => Ok(Some(parse_timestamp(v, field, db_path)?)),
    }
}

fn enum_label<T: serde::de::DeserializeOwned>(
    label: &str,
    field: &str,
    db_path: &Path,
) -> CaduceusResult<T> {
    serde_json::from_str::<T>(&format!("\"{label}\""))
        .map_err(|_| corrupt(db_path, format!("invalid {field} label {label:?}")))
}

fn load_queue_sqlite(
    conn: &rusqlite::Connection,
    state_dir: &Path,
) -> CaduceusResult<ReviewQueueState> {
    let db_path = state_dir.join(crate::state::store::DB_FILENAME);
    let mut stmt = conn
        .prepare(
            "SELECT review_key, owner, repo, pull_request, head_sha, base_sha, base_ref,
                    merge_base, phase, attempts, last_error, last_run_id, next_attempt_at,
                    queued_at, updated_at, review_generation, blocked_source,
                    blocked_recovery_hint
             FROM review_queue_entries",
        )
        .map_err(|e| {
            corrupt(
                &db_path,
                format!("cannot prepare review_queue_entries select: {e}"),
            )
        })?;
    let rows = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, i64>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, String>(5)?,
                row.get::<_, String>(6)?,
                row.get::<_, String>(7)?,
                row.get::<_, String>(8)?,
                row.get::<_, i64>(9)?,
                row.get::<_, Option<String>>(10)?,
                row.get::<_, Option<String>>(11)?,
                row.get::<_, Option<String>>(12)?,
                row.get::<_, String>(13)?,
                row.get::<_, String>(14)?,
                row.get::<_, i64>(15)?,
                row.get::<_, Option<String>>(16)?,
                row.get::<_, Option<String>>(17)?,
            ))
        })
        .map_err(|e| corrupt(&db_path, format!("cannot read review_queue_entries: {e}")))?;

    let mut entries = BTreeMap::new();
    for row in rows {
        let (
            review_key,
            owner,
            repo,
            pull_request,
            head_sha,
            base_sha,
            base_ref,
            merge_base,
            phase_str,
            attempts,
            last_error,
            last_run_id,
            next_attempt_at,
            queued_at,
            updated_at,
            review_generation,
            blocked_source,
            blocked_recovery_hint,
        ) = row.map_err(|e| corrupt(&db_path, format!("cannot decode review queue row: {e}")))?;
        let pull_request =
            parse_pr_u64(pull_request).map_err(|e| corrupt(&db_path, e.to_string()))?;
        let target = ReviewTarget {
            repository: repository_from_columns(&owner, &repo),
            pull_request,
            head_sha,
            base_sha,
            base_ref,
            merge_base,
        };
        let phase = enum_label::<ReviewPhase>(&phase_str, "review phase", &db_path)?;
        let entry = ReviewQueueEntry {
            target,
            phase,
            attempts: parse_attempt_count(attempts, "attempts")
                .map_err(|e| corrupt(&db_path, e.to_string()))?,
            last_error,
            last_run_id,
            next_attempt_at: parse_optional_timestamp(
                next_attempt_at,
                "next_attempt_at",
                &db_path,
            )?,
            queued_at: parse_timestamp(queued_at, "queued_at", &db_path)?,
            updated_at: parse_timestamp(updated_at, "updated_at", &db_path)?,
            review_generation: parse_generation(review_generation)
                .map_err(|e| corrupt(&db_path, e.to_string()))?,
            blocked_source,
            blocked_recovery_hint,
        };
        crate::review::validate_review_target(&entry.target)
            .map_err(|e| corrupt(&db_path, format!("review queue row invalid: {e}")))?;
        let key = review_queue_key(&entry.target);
        if review_key != key {
            return Err(corrupt(
                &db_path,
                format!("review queue key drift: stored {review_key:?}, computed {key:?}"),
            ));
        }
        entries.insert(key, entry);
    }
    Ok(ReviewQueueState {
        version: REVIEW_QUEUE_FILE_VERSION,
        entries,
    })
}

pub(crate) fn persist_queue_sqlite(
    conn: &rusqlite::Connection,
    queue: &ReviewQueueState,
) -> CaduceusResult<()> {
    // Mirror the issue queue's DELETE-then-INSERT persist shape; the
    // review queue is tens of rows at this scale.
    conn.execute("DELETE FROM review_queue_entries", [])
        .map_err(|e| corrupt_store(format!("cannot clear review_queue_entries: {e}")))?;
    for (key, entry) in &queue.entries {
        conn.execute(
            "INSERT INTO review_queue_entries
             (review_key, owner, repo, pull_request, head_sha, base_sha, base_ref,
              merge_base, phase, attempts, last_error, last_run_id, next_attempt_at,
              queued_at, updated_at, review_generation, blocked_source,
              blocked_recovery_hint)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18)",
            params![
                key,
                entry.target.repository.owner.to_lowercase(),
                entry.target.repository.repo.to_lowercase(),
                entry.target.pull_request as i64,
                entry.target.head_sha,
                entry.target.base_sha,
                entry.target.base_ref,
                entry.target.merge_base,
                entry.phase.as_str(),
                entry.attempts as i64,
                entry.last_error,
                entry.last_run_id,
                entry.next_attempt_at.map(|dt| dt.to_rfc3339()),
                entry.queued_at.to_rfc3339(),
                entry.updated_at.to_rfc3339(),
                entry.review_generation as i64,
                entry.blocked_source,
                entry.blocked_recovery_hint,
            ],
        )
        .map_err(|e| corrupt_store(format!("cannot persist review queue entry {key}: {e}")))?;
    }
    Ok(())
}

fn load_state_map_sqlite(
    conn: &rusqlite::Connection,
    state_dir: &Path,
) -> CaduceusResult<ReviewStateMap> {
    let db_path = state_dir.join(crate::state::store::DB_FILENAME);
    let mut stmt = conn
        .prepare(
            "SELECT owner, repo, pull_request, last_reviewed_head_sha, last_verdict,
                    last_reviewed_at, sticky_comment_id, last_run_id, review_generation,
                    publication_state, publication_attempt_count, next_publish_at,
                    last_publish_error, last_published_verdict, check_state,
                    check_head_sha, check_run_id, check_review_generation,
                    check_conclusion, check_last_error, check_last_error_class,
                    check_attempt_count, check_next_attempt_at
             FROM review_state",
        )
        .map_err(|e| corrupt(&db_path, format!("cannot prepare review_state select: {e}")))?;
    let rows = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, Option<String>>(5)?,
                row.get::<_, Option<i64>>(6)?,
                row.get::<_, Option<String>>(7)?,
                row.get::<_, i64>(8)?,
                row.get::<_, String>(9)?,
                row.get::<_, i64>(10)?,
                row.get::<_, Option<String>>(11)?,
                row.get::<_, Option<String>>(12)?,
                row.get::<_, Option<String>>(13)?,
                row.get::<_, String>(14)?,
                row.get::<_, Option<String>>(15)?,
                row.get::<_, Option<i64>>(16)?,
                row.get::<_, Option<i64>>(17)?,
                row.get::<_, Option<String>>(18)?,
                row.get::<_, Option<String>>(19)?,
                row.get::<_, Option<String>>(20)?,
                row.get::<_, i64>(21)?,
                row.get::<_, Option<String>>(22)?,
            ))
        })
        .map_err(|e| corrupt(&db_path, format!("cannot read review_state: {e}")))?;

    let mut states = BTreeMap::new();
    for row in rows {
        let (
            owner,
            repo,
            pull_request,
            last_reviewed_head_sha,
            last_verdict,
            last_reviewed_at,
            sticky_comment_id,
            last_run_id,
            review_generation,
            publication_state,
            publication_attempt_count,
            next_publish_at,
            last_publish_error,
            last_published_verdict,
            check_state,
            check_head_sha,
            check_run_id,
            check_review_generation,
            check_conclusion,
            check_last_error,
            check_last_error_class,
            check_attempt_count,
            check_next_attempt_at,
        ) = row.map_err(|e| corrupt(&db_path, format!("cannot decode review state row: {e}")))?;
        let pr = parse_pr_u64(pull_request).map_err(|e| corrupt(&db_path, e.to_string()))?;
        let last_verdict = match last_verdict.as_deref() {
            None => None,
            Some(label) => Some(enum_label::<crate::review::Verdict>(
                label,
                "last_verdict",
                &db_path,
            )?),
        };
        let last_published_verdict = match last_published_verdict.as_deref() {
            None => None,
            Some(label) => Some(enum_label::<crate::review::Verdict>(
                label,
                "last_published_verdict",
                &db_path,
            )?),
        };
        let publication_state = enum_label::<crate::review::PublicationState>(
            &publication_state,
            "publication_state",
            &db_path,
        )?;
        let sticky_comment_id = match sticky_comment_id {
            Some(v) => Some(
                u64::try_from(v)
                    .map_err(|_| corrupt(&db_path, format!("negative sticky_comment_id {v}")))?,
            ),
            None => None,
        };
        let check_state =
            enum_label::<crate::review::CheckState>(&check_state, "check_state", &db_path)?;
        let check_conclusion = match check_conclusion.as_deref() {
            None => None,
            Some(label) => Some(enum_label::<crate::review::CheckConclusion>(
                label,
                "check_conclusion",
                &db_path,
            )?),
        };
        let check_last_error_class = match check_last_error_class.as_deref() {
            None => None,
            Some(label) => Some(enum_label::<crate::review::CheckLaneErrorClass>(
                label,
                "check_last_error_class",
                &db_path,
            )?),
        };
        let check_run_id = match check_run_id {
            Some(v) => Some(
                u64::try_from(v)
                    .map_err(|_| corrupt(&db_path, format!("negative check_run_id {v}")))?,
            ),
            None => None,
        };
        let check_review_generation =
            match check_review_generation {
                Some(v) if v > 0 => Some(u64::try_from(v).map_err(|_| {
                    corrupt(&db_path, format!("negative check_review_generation {v}"))
                })?),
                Some(v) => {
                    return Err(corrupt(
                        &db_path,
                        format!("check_review_generation {v} is invalid"),
                    ));
                }
                None => None,
            };
        let state = ReviewState {
            repository: repository_from_columns(&owner, &repo),
            pull_request: pr,
            last_reviewed_head_sha,
            last_verdict,
            last_published_verdict,
            last_reviewed_at: parse_optional_timestamp(
                last_reviewed_at,
                "last_reviewed_at",
                &db_path,
            )?,
            sticky_comment_id,
            last_run_id,
            review_generation: parse_generation(review_generation)
                .map_err(|e| corrupt(&db_path, e.to_string()))?,
            publication_state,
            publication_attempt_count: parse_attempt_count(
                publication_attempt_count,
                "publication_attempt_count",
            )
            .map_err(|e| corrupt(&db_path, e.to_string()))?,
            next_publish_at: parse_optional_timestamp(
                next_publish_at,
                "next_publish_at",
                &db_path,
            )?,
            last_publish_error,
            check_state,
            check_head_sha,
            check_run_id,
            check_review_generation,
            check_conclusion,
            check_last_error,
            check_last_error_class,
            check_attempt_count: parse_attempt_count(check_attempt_count, "check_attempt_count")
                .map_err(|e| corrupt(&db_path, e.to_string()))?,
            check_next_attempt_at: parse_optional_timestamp(
                check_next_attempt_at,
                "check_next_attempt_at",
                &db_path,
            )?,
        };
        validated_review_state(&state).map_err(|e| corrupt(&db_path, e.to_string()))?;
        let key = review_state_key(&state.repository, state.pull_request);
        if key != format!("{owner}/{repo}#{pr}") {
            return Err(corrupt(
                &db_path,
                format!("review state key drift: stored {owner}/{repo}#{pr}, computed {key}"),
            ));
        }
        states.insert(key, state);
    }
    Ok(ReviewStateMap {
        version: REVIEW_STATE_FILE_VERSION,
        states,
    })
}

pub(crate) fn persist_state_map_sqlite(
    conn: &rusqlite::Connection,
    states: &ReviewStateMap,
) -> CaduceusResult<()> {
    // Upsert-by-key: one row per (repo, pr), targeted writes (the
    // state store is NOT DELETE-all — the current pointer is
    // per-key).
    for (key, state) in &states.states {
        conn.execute(
            "INSERT INTO review_state
             (owner, repo, pull_request, last_reviewed_head_sha, last_verdict,
              last_reviewed_at, sticky_comment_id, last_run_id, review_generation,
              publication_state, publication_attempt_count, next_publish_at,
              last_publish_error, last_published_verdict, check_state,
              check_head_sha, check_run_id, check_review_generation,
              check_conclusion, check_last_error, check_last_error_class,
              check_attempt_count, check_next_attempt_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14,
                     ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22, ?23)
             ON CONFLICT(owner, repo, pull_request) DO UPDATE SET
                last_reviewed_head_sha = excluded.last_reviewed_head_sha,
                last_verdict = excluded.last_verdict,
                last_reviewed_at = excluded.last_reviewed_at,
                sticky_comment_id = excluded.sticky_comment_id,
                last_run_id = excluded.last_run_id,
                review_generation = excluded.review_generation,
                publication_state = excluded.publication_state,
                publication_attempt_count = excluded.publication_attempt_count,
                next_publish_at = excluded.next_publish_at,
                last_publish_error = excluded.last_publish_error,
                last_published_verdict = excluded.last_published_verdict,
                check_state = excluded.check_state,
                check_head_sha = excluded.check_head_sha,
                check_run_id = excluded.check_run_id,
                check_review_generation = excluded.check_review_generation,
                check_conclusion = excluded.check_conclusion,
                check_last_error = excluded.check_last_error,
                check_last_error_class = excluded.check_last_error_class,
                check_attempt_count = excluded.check_attempt_count,
                check_next_attempt_at = excluded.check_next_attempt_at",
            params![
                state.repository.owner.to_lowercase(),
                state.repository.repo.to_lowercase(),
                state.pull_request as i64,
                state.last_reviewed_head_sha,
                state.last_verdict.as_ref().map(|v| serde_json::to_string(v)
                    .unwrap_or_default()
                    .trim_matches('"')
                    .to_string()),
                state.last_reviewed_at.map(|dt| dt.to_rfc3339()),
                state.sticky_comment_id.map(|v| v as i64),
                state.last_run_id,
                state.review_generation as i64,
                serde_json::to_string(&state.publication_state)
                    .unwrap_or_default()
                    .trim_matches('"')
                    .to_string(),
                state.publication_attempt_count as i64,
                state.next_publish_at.map(|dt| dt.to_rfc3339()),
                state.last_publish_error,
                state
                    .last_published_verdict
                    .as_ref()
                    .map(|v| serde_json::to_string(v)
                        .unwrap_or_default()
                        .trim_matches('"')
                        .to_string()),
                serde_json::to_string(&state.check_state)
                    .unwrap_or_default()
                    .trim_matches('"')
                    .to_string(),
                state.check_head_sha,
                state.check_run_id.map(|v| v as i64),
                state.check_review_generation.map(|v| v as i64),
                state.check_conclusion.as_ref().map(|v| {
                    serde_json::to_string(v)
                        .unwrap_or_default()
                        .trim_matches('"')
                        .to_string()
                }),
                state.check_last_error,
                state.check_last_error_class.as_ref().map(|v| {
                    serde_json::to_string(v)
                        .unwrap_or_default()
                        .trim_matches('"')
                        .to_string()
                }),
                state.check_attempt_count as i64,
                state.check_next_attempt_at.map(|dt| dt.to_rfc3339()),
            ],
        )
        .map_err(|e| corrupt_store(format!("cannot persist review state {key}: {e}")))?;
    }
    Ok(())
}

/// Decode one `review_history` result row (the eight-column
/// SELECT shape shared by every history query) into a validated
/// [`ReviewHistoryRow`].
fn decode_history_row(row: &rusqlite::Row<'_>, db_path: &Path) -> CaduceusResult<ReviewHistoryRow> {
    let decode =
        |e: rusqlite::Error| corrupt(db_path, format!("cannot decode review history row: {e}"));
    let review_run_id: String = row.get(0).map_err(decode)?;
    let owner: String = row.get(1).map_err(decode)?;
    let repo: String = row.get(2).map_err(decode)?;
    let pull_request: i64 = row.get(3).map_err(decode)?;
    let head_sha: String = row.get(4).map_err(decode)?;
    let review_generation: i64 = row.get(5).map_err(decode)?;
    let completed_at: String = row.get(6).map_err(decode)?;
    let result_json: String = row.get(7).map_err(decode)?;
    let pr = parse_pr_u64(pull_request).map_err(|e| corrupt(db_path, e.to_string()))?;
    let decoded = ReviewHistoryRow {
        review_run_id,
        repository: repository_from_columns(&owner, &repo),
        pull_request: pr,
        head_sha,
        review_generation: parse_generation(review_generation)
            .map_err(|e| corrupt(db_path, e.to_string()))?,
        completed_at: parse_timestamp(completed_at, "completed_at", db_path)?,
        result_json,
    };
    validate_history_row(&decoded).map_err(|e| corrupt(db_path, e.to_string()))?;
    Ok(decoded)
}

fn load_history_sqlite(
    conn: &rusqlite::Connection,
    state_dir: &Path,
) -> CaduceusResult<ReviewHistoryFile> {
    let db_path = state_dir.join(crate::state::store::DB_FILENAME);
    let mut stmt = conn
        .prepare(
            "SELECT review_run_id, owner, repo, pull_request, head_sha, review_generation,
                    completed_at, result_json
             FROM review_history
             ORDER BY rowid",
        )
        .map_err(|e| {
            corrupt(
                &db_path,
                format!("cannot prepare review_history select: {e}"),
            )
        })?;
    let mut rows = stmt
        .query([])
        .map_err(|e| corrupt(&db_path, format!("cannot read review_history: {e}")))?;
    let mut out = Vec::new();
    while let Some(row) = rows
        .next()
        .map_err(|e| corrupt(&db_path, format!("cannot read review_history: {e}")))?
    {
        out.push(decode_history_row(row, &db_path)?);
    }
    Ok(ReviewHistoryFile {
        version: REVIEW_HISTORY_FILE_VERSION,
        rows: out,
    })
}

pub(crate) fn persist_history_sqlite(
    conn: &rusqlite::Connection,
    history: &ReviewHistoryFile,
) -> CaduceusResult<()> {
    // Bulk-import insert-only (the migration path). The unique
    // run_id PK makes a re-import idempotent no-op at the SQL
    // level. The one DELETE path in this store is retention
    // pruning (`prune_expired_review_history_sqlite`), which
    // protection-guards the newest row per (repo, pr, head).
    for row in &history.rows {
        conn.execute(
            "INSERT INTO review_history
             (review_run_id, owner, repo, pull_request, head_sha, review_generation,
              completed_at, result_json)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT(review_run_id) DO NOTHING",
            params![
                row.review_run_id,
                row.repository.owner.to_lowercase(),
                row.repository.repo.to_lowercase(),
                row.pull_request as i64,
                row.head_sha,
                row.review_generation as i64,
                row.completed_at.to_rfc3339(),
                row.result_json,
            ],
        )
        .map_err(|e| {
            corrupt_store(format!(
                "cannot append review history row {}: {e}",
                row.review_run_id
            ))
        })?;
    }
    Ok(())
}

/// The duplicate-append error shared by both backends: a second
/// append of the same `review_run_id` is a hard error, never a
/// dedup (see [`ReviewStore::append_history`]).
fn duplicate_history_error(run_id: &str) -> CaduceusError {
    CaduceusError::StateCorrupt {
        path: PathBuf::from("<review-history>"),
        message: format!("duplicate review_run_id {run_id} — completed runs are never re-appended"),
    }
}

/// Append exactly one history row on SQLite. The `review_run_id`
/// PK conflict affects zero rows, which surfaces as the shared
/// duplicate error — no table load, no re-insert of prior rows.
fn append_history_sqlite(
    conn: &rusqlite::Connection,
    row: &ReviewHistoryRow,
) -> CaduceusResult<()> {
    let inserted = conn
        .execute(
            "INSERT INTO review_history
             (review_run_id, owner, repo, pull_request, head_sha, review_generation,
              completed_at, result_json)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT(review_run_id) DO NOTHING",
            params![
                row.review_run_id,
                row.repository.owner.to_lowercase(),
                row.repository.repo.to_lowercase(),
                row.pull_request as i64,
                row.head_sha,
                row.review_generation as i64,
                row.completed_at.to_rfc3339(),
                row.result_json,
            ],
        )
        .map_err(|e| {
            corrupt_store(format!(
                "cannot append review history row {}: {e}",
                row.review_run_id
            ))
        })?;
    if inserted == 0 {
        return Err(duplicate_history_error(&row.review_run_id));
    }
    Ok(())
}

/// Rows deletable by retention share one predicate: completed
/// before the cutoff AND not the newest row for their
/// `(owner, repo, pull_request, head_sha)` tuple. The
/// newest-row protection is load-bearing — the publication
/// finalize path requires the latest history row for its head
/// to exist (`history_for_head_sha(...).last()`), so a pending
/// publication's row must never age out from under it.
const HISTORY_RETENTION_PREDICATE: &str = "h.completed_at < ?1 AND EXISTS \
    (SELECT 1 FROM review_history n \
     WHERE n.owner = h.owner AND n.repo = h.repo \
       AND n.pull_request = h.pull_request AND n.head_sha = h.head_sha \
       AND n.rowid > h.rowid)";

/// Prune review-history rows older than `retention_days`,
/// returning `(rows_pruned, result_json_bytes_pruned)` for
/// honest operator reporting. The newest row per `(repo, pr,
/// head_sha)` tuple is always retained (see
/// [`HISTORY_RETENTION_PREDICATE`]). Windows past ~100 years
/// prune nothing (nothing can be that old, and the bound keeps
/// the date math overflow-free). SQLite deletes in batches of
/// 1000 inside one immediate transaction; the JSON legacy leg
/// rewrites the file only when something was pruned.
pub fn prune_expired_review_history(
    state_dir: &Path,
    retention_days: u64,
    use_sqlite: bool,
) -> CaduceusResult<(u64, u64)> {
    if retention_days > 36_500 {
        return Ok((0, 0));
    }
    // The 36_500-day bound above keeps this subtraction inside
    // chrono's representable range.
    let cutoff = Utc::now() - chrono::TimeDelta::days(retention_days as i64);
    if use_sqlite {
        prune_expired_review_history_sqlite(state_dir, &cutoff.to_rfc3339())
    } else {
        prune_expired_review_history_json(state_dir, cutoff)
    }
}

pub fn prune_expired_ci_rejections(
    state_dir: &Path,
    now: DateTime<Utc>,
    retention_days: u64,
    use_sqlite: bool,
) -> CaduceusResult<u64> {
    if retention_days > 36_500 {
        return Ok(0);
    }
    let backing = if use_sqlite {
        state_dir.join(crate::state::store::DB_FILENAME)
    } else {
        state_dir.join(REVIEW_CI_REJECTIONS_FILENAME)
    };
    if !backing.exists() {
        return Ok(0);
    }
    let cutoff = now - chrono::TimeDelta::days(retention_days as i64);
    if use_sqlite {
        prune_expired_ci_rejections_sqlite(state_dir, cutoff)
    } else {
        prune_expired_ci_rejections_json(state_dir, cutoff)
    }
}

fn prune_expired_ci_rejections_sqlite(
    state_dir: &Path,
    cutoff: DateTime<Utc>,
) -> CaduceusResult<u64> {
    let db_path = state_dir.join(crate::state::store::DB_FILENAME);
    let conn = crate::state::store::open_in(state_dir)?;
    // Read-only pre-check: an idle tick with nothing expired must
    // not start a write transaction.
    let mut probe = load_ci_rejections_sqlite(&conn, state_dir)?;
    if probe.prune_expired(cutoff) == 0 {
        return Ok(0);
    }
    conn.execute("BEGIN IMMEDIATE", [])
        .map_err(|e| CaduceusError::StateCorrupt {
            path: db_path.clone(),
            message: format!("cannot begin CI rejection retention transaction: {e}"),
        })?;
    let result = (|| {
        let mut file = load_ci_rejections_sqlite(&conn, state_dir)?;
        let pruned = file.prune_expired(cutoff);
        if pruned > 0 {
            persist_ci_rejections_sqlite(&conn, &file)?;
        }
        Ok::<u64, CaduceusError>(pruned as u64)
    })();
    match &result {
        Ok(_) => conn
            .execute("COMMIT", [])
            .map_err(|e| CaduceusError::StateCorrupt {
                path: db_path,
                message: format!("cannot commit CI rejection retention: {e}"),
            })
            .map(|_| result.unwrap_or(0)),
        Err(_) => {
            let _ = conn.execute("ROLLBACK", []);
            result
        }
    }
}

fn prune_expired_ci_rejections_json(
    state_dir: &Path,
    cutoff: DateTime<Utc>,
) -> CaduceusResult<u64> {
    // Same exclusive flock discipline as the history JSON leg: the
    // load-prune-rewrite must be atomic against concurrent appends.
    let lock_path = state_dir.join(REVIEW_LOCK_FILENAME);
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)?;
    file.lock_exclusive().map_err(into_lock_error)?;
    let result = prune_expired_ci_rejections_json_locked(state_dir, cutoff);
    if let Err(err) = file.unlock() {
        tracing::debug!(
            error = %scrub(&format!("{err:?}")),
            "ci rejection retention unlock"
        );
    }
    result
}

fn prune_expired_ci_rejections_json_locked(
    state_dir: &Path,
    cutoff: DateTime<Utc>,
) -> CaduceusResult<u64> {
    let path = state_dir.join(REVIEW_CI_REJECTIONS_FILENAME);
    let mut file = load_ci_rejections_json(&path)?;
    let pruned = file.prune_expired(cutoff);
    if pruned > 0 {
        let body = serialize_review_ci_rejections(&file)?;
        atomic_write(&path, body.as_bytes())?;
        sync_dir(state_dir)?;
    }
    Ok(pruned as u64)
}

fn prune_expired_review_history_sqlite(
    state_dir: &Path,
    cutoff_rfc3339: &str,
) -> CaduceusResult<(u64, u64)> {
    let db_path = state_dir.join(crate::state::store::DB_FILENAME);
    let conn = crate::state::store::open_in(state_dir)?;
    conn.execute("BEGIN IMMEDIATE", [])
        .map_err(|e| CaduceusError::StateCorrupt {
            path: db_path.clone(),
            message: format!("cannot begin review history retention transaction: {e}"),
        })?;
    let outcome = prune_expired_review_history_sqlite_inner(&conn, cutoff_rfc3339);
    match &outcome {
        Ok(_) => {
            conn.execute("COMMIT", [])
                .map_err(|e| CaduceusError::StateCorrupt {
                    path: db_path.clone(),
                    message: format!("cannot commit review history retention: {e}"),
                })?;
        }
        Err(_) => {
            let _ = conn.execute("ROLLBACK", []);
        }
    }
    outcome
}

fn prune_expired_review_history_sqlite_inner(
    conn: &rusqlite::Connection,
    cutoff_rfc3339: &str,
) -> CaduceusResult<(u64, u64)> {
    let count_sql = format!(
        "SELECT COUNT(*), COALESCE(SUM(LENGTH(CAST(result_json AS BLOB))), 0) \
         FROM review_history h WHERE {HISTORY_RETENTION_PREDICATE}"
    );
    let (rows, bytes): (i64, i64) = conn
        .query_row(&count_sql, params![cutoff_rfc3339], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .map_err(|e| corrupt_store(format!("cannot count expired review history rows: {e}")))?;
    if rows == 0 {
        return Ok((0, 0));
    }
    let delete_sql = format!(
        "DELETE FROM review_history WHERE rowid IN \
         (SELECT rowid FROM review_history h WHERE {HISTORY_RETENTION_PREDICATE} LIMIT 1000)"
    );
    let mut pruned: u64 = 0;
    loop {
        let removed = conn
            .execute(&delete_sql, params![cutoff_rfc3339])
            .map_err(|e| corrupt_store(format!("cannot prune expired review history rows: {e}")))?;
        pruned += removed as u64;
        if removed == 0 {
            break;
        }
    }
    Ok((pruned, bytes.max(0) as u64))
}

fn prune_expired_review_history_json(
    state_dir: &Path,
    cutoff: DateTime<Utc>,
) -> CaduceusResult<(u64, u64)> {
    // Same exclusive flock discipline as every other JSON history
    // mutation (`with_exclusive`): the load-prune-rewrite must be
    // atomic against concurrent appends, or the last writer's
    // rewrite silently drops the other's change.
    let lock_path = state_dir.join(REVIEW_LOCK_FILENAME);
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)?;
    file.lock_exclusive().map_err(into_lock_error)?;
    let result = prune_expired_review_history_json_locked(state_dir, cutoff);
    if let Err(err) = file.unlock() {
        tracing::debug!(
            error = %scrub(&format!("{err:?}")),
            "review history retention unlock"
        );
    }
    result
}

fn prune_expired_review_history_json_locked(
    state_dir: &Path,
    cutoff: DateTime<Utc>,
) -> CaduceusResult<(u64, u64)> {
    let path = state_dir.join(REVIEW_HISTORY_FILENAME);
    let mut file = load_history_json(&path)?;
    // Newest-row protection, same rule as the SQLite predicate:
    // the last row per (owner, repo, pr, head) in append order
    // is never pruned, however old.
    let mut last_index: BTreeMap<(String, String, u64, String), usize> = BTreeMap::new();
    for (index, row) in file.rows.iter().enumerate() {
        last_index.insert(
            (
                row.repository.owner.to_lowercase(),
                row.repository.repo.to_lowercase(),
                row.pull_request,
                row.head_sha.clone(),
            ),
            index,
        );
    }
    let mut kept: Vec<ReviewHistoryRow> = Vec::with_capacity(file.rows.len());
    let mut pruned: u64 = 0;
    let mut bytes: u64 = 0;
    for (index, row) in file.rows.into_iter().enumerate() {
        let key = (
            row.repository.owner.to_lowercase(),
            row.repository.repo.to_lowercase(),
            row.pull_request,
            row.head_sha.clone(),
        );
        let protected = last_index.get(&key) == Some(&index);
        if !protected && row.completed_at < cutoff {
            pruned += 1;
            bytes += row.result_json.len() as u64;
        } else {
            kept.push(row);
        }
    }
    if pruned > 0 {
        file.rows = kept;
        let body = serialize_review_history(&file)?;
        atomic_write(&path, body.as_bytes())?;
        sync_dir(state_dir)?;
    }
    Ok((pruned, bytes))
}

fn load_ci_rejections_sqlite(
    conn: &rusqlite::Connection,
    state_dir: &Path,
) -> CaduceusResult<CiRejectionFile> {
    let db_path = state_dir.join(crate::state::store::DB_FILENAME);
    let mut stmt = conn
        .prepare(
            "SELECT owner, repo, pull_request, head_sha,
                    first_rejected_at, last_checked_at, recheck_count, next_recheck_at,
                    pr_updated_at
             FROM review_ci_rejections
             ORDER BY owner, repo, pull_request, head_sha",
        )
        .map_err(|e| {
            corrupt(
                &db_path,
                format!("cannot prepare review_ci_rejections select: {e}"),
            )
        })?;
    let rows = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, Option<String>>(5)?,
                row.get::<_, i64>(6)?,
                row.get::<_, Option<String>>(7)?,
                row.get::<_, Option<String>>(8)?,
            ))
        })
        .map_err(|e| corrupt(&db_path, format!("cannot read review_ci_rejections: {e}")))?;
    let mut out = Vec::new();
    for row in rows {
        let (
            owner,
            repo,
            pull_request,
            head_sha,
            first_rejected_at,
            last_checked_at,
            recheck_count,
            next_recheck_at,
            pr_updated_at,
        ) = row.map_err(|e| corrupt(&db_path, format!("cannot read rejection row: {e}")))?;
        let rejection = CiRejection {
            repository: repository_from_columns(&owner, &repo),
            pull_request: parse_pr_u64(pull_request)?,
            head_sha,
            first_rejected_at: parse_optional_timestamp(
                first_rejected_at,
                "first_rejected_at",
                &db_path,
            )?,
            last_checked_at: parse_optional_timestamp(
                last_checked_at,
                "last_checked_at",
                &db_path,
            )?,
            recheck_count: parse_attempt_count(recheck_count, "recheck_count")?,
            next_recheck_at: parse_optional_timestamp(
                next_recheck_at,
                "next_recheck_at",
                &db_path,
            )?,
            pr_updated_at: parse_optional_timestamp(pr_updated_at, "pr_updated_at", &db_path)?,
        };
        validate_ci_rejection(&rejection).map_err(|e| corrupt(&db_path, e.to_string()))?;
        out.push(rejection);
    }
    Ok(CiRejectionFile {
        version: REVIEW_CI_REJECTIONS_FILE_VERSION,
        rejections: out,
    })
}

/// Keyed SQLite read for one `(repo, pr)` — uses the composite index
/// instead of scanning the whole rejection table each discovery row.
fn load_ci_rejected_shas_sqlite(
    conn: &rusqlite::Connection,
    state_dir: &Path,
    repo: &RepositoryId,
    pr: u64,
) -> CaduceusResult<Vec<String>> {
    let db_path = state_dir.join(crate::state::store::DB_FILENAME);
    let owner = repo.owner.to_ascii_lowercase();
    let name = repo.repo.to_ascii_lowercase();
    let mut stmt = conn
        .prepare(
            "SELECT head_sha FROM review_ci_rejections
             WHERE owner = ?1 AND repo = ?2 AND pull_request = ?3
             ORDER BY head_sha",
        )
        .map_err(|e| {
            corrupt(
                &db_path,
                format!("cannot prepare review_ci_rejections keyed select: {e}"),
            )
        })?;
    let rows = stmt
        .query_map(params![owner, name, pr as i64], |row| {
            row.get::<_, String>(0)
        })
        .map_err(|e| {
            corrupt(
                &db_path,
                format!("cannot read keyed review_ci_rejections: {e}"),
            )
        })?;
    let mut out = Vec::new();
    for row in rows {
        let head_sha =
            row.map_err(|e| corrupt(&db_path, format!("cannot read rejection sha: {e}")))?;
        out.push(head_sha);
    }
    Ok(out)
}

pub(crate) fn persist_ci_rejections_sqlite(
    conn: &rusqlite::Connection,
    file: &CiRejectionFile,
) -> CaduceusResult<()> {
    conn.execute("DELETE FROM review_ci_rejections", [])
        .map_err(|e| corrupt_store(format!("cannot clear review_ci_rejections: {e}")))?;
    for row in &file.rejections {
        conn.execute(
            "INSERT INTO review_ci_rejections (
                owner, repo, pull_request, head_sha,
                first_rejected_at, last_checked_at, recheck_count, next_recheck_at,
                pr_updated_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                row.repository.owner.to_lowercase(),
                row.repository.repo.to_lowercase(),
                row.pull_request as i64,
                row.head_sha,
                row.first_rejected_at.map(|dt| dt.to_rfc3339()),
                row.last_checked_at.map(|dt| dt.to_rfc3339()),
                row.recheck_count as i64,
                row.next_recheck_at.map(|dt| dt.to_rfc3339()),
                row.pr_updated_at.map(|dt| dt.to_rfc3339()),
            ],
        )
        .map_err(|e| {
            corrupt_store(format!(
                "cannot persist CI rejection {}/{}#{}@{}: {e}",
                row.repository.owner, row.repository.repo, row.pull_request, row.head_sha
            ))
        })?;
    }
    Ok(())
}
