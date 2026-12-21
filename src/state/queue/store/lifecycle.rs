use super::super::{
    display_digest, into_lock_error, Phase, QueueState, StateStore, StateStoreBackend, TicketType,
    CLAIMS_DIRNAME, STATE_FILENAME, STATE_LOCK_FILENAME,
};
use super::backend::{load_validated_sqlite, SQLITE_TX_CONN};
use std::fs::{self, OpenOptions};
use std::path::{Path, PathBuf};

use chrono::Utc;

use crate::infra::error::{scrub, CaduceusResult};
use crate::runtime::audit::{
    emit_investigation_archived, emit_review_migration_terminated_investigation,
};

/// Reconcile reason recorded on every row the v2.0.0 startup pass
/// terminates. The literal cites the issue so operators
/// grepping logs land on the removal rationale.
const RECONCILE_TERMINATION_REASON: &str = "investigation removed in v2.0.0 (#331); terminated \
                                            by the startup reconcile pass — no \
                                            work was executed";

impl StateStore {
    /// Open the store. Creates the state directory and the
    /// `claims/` subdirectory if they are missing, validates the
    /// existing `state.json` if one is present, and returns the
    /// store handle.
    ///
    /// A missing `state.json` is treated as the empty version-1
    /// envelope. A present but malformed file is preserved and
    /// returned as [`CaduceusError::StateCorrupt`].
    pub fn open(state_dir: &Path) -> CaduceusResult<Self> {
        fs::create_dir_all(state_dir)?;
        let claims_dir = state_dir.join(CLAIMS_DIRNAME);
        fs::create_dir_all(&claims_dir)?;
        let state_path = state_dir.join(STATE_FILENAME);
        let lock_path = state_dir.join(STATE_LOCK_FILENAME);
        let store = Self {
            state_dir: state_dir.to_path_buf(),
            claims_dir,
            backend: StateStoreBackend::Json {
                state_path: state_path.clone(),
                lock_path: lock_path.clone(),
                state_dir: state_dir.to_path_buf(),
            },
        };
        // Force a load+validate at open so a corrupt file is
        // reported immediately rather than on the first mutation.
        store.load_validated()?;
        // Startup reconcile pass: terminate any
        // non-terminal Investigation row on EVERY store open,
        // independent of the migration chain. A failed reconcile must
        // fail the open — never silently skip termination.
        store.reconcile_legacy_investigation()?;
        Ok(store)
    }

    /// Open a SQLite-backed store. Creates the state directory and
    /// the `claims/` subdirectory if they are missing and ensures
    /// the database schema is present. Claim files remain on disk for
    /// both backends per the crash-safety contract.
    pub fn open_sqlite(state_dir: &Path) -> CaduceusResult<Self> {
        fs::create_dir_all(state_dir)?;
        let claims_dir = state_dir.join(CLAIMS_DIRNAME);
        fs::create_dir_all(&claims_dir)?;
        // Open the database once to initialize the schema; further
        // operations open their own short-lived connections so the
        // store remains `Send`/`Sync` and can be shared across async
        // tasks via `Arc`.
        let _conn = crate::state::store::open_in(state_dir)?;
        let store = Self {
            state_dir: state_dir.to_path_buf(),
            claims_dir,
            backend: StateStoreBackend::Sqlite(state_dir.to_path_buf()),
        };
        // Like the JSON path, force a load so a corrupt/unknown
        // schema is reported at open time.
        let _ = store.load_validated()?;
        // Startup reconcile pass: same contract
        // as the JSON backend — fired on every store open, errors
        // propagate and fail the open.
        store.reconcile_legacy_investigation()?;
        Ok(store)
    }

    /// Path of the active state file (mainly for status/diagnostic
    /// code paths).
    pub fn state_path(&self) -> PathBuf {
        match &self.backend {
            StateStoreBackend::Json { state_path, .. } => state_path.clone(),
            StateStoreBackend::Sqlite(state_dir) => {
                state_dir.join(crate::state::store::DB_FILENAME)
            }
        }
    }

    /// Path of the claims directory.
    pub fn claims_dir(&self) -> PathBuf {
        self.claims_dir.clone()
    }

    /// Path of the directory backing this store.
    pub fn state_dir(&self) -> PathBuf {
        self.state_dir.clone()
    }

    /// Read the queue state under a shared `flock`. Never rewrites
    /// the file — `mtime` is preserved across repeated calls. A
    /// missing state file is treated as the empty version-1
    /// envelope.
    pub fn snapshot(&self) -> CaduceusResult<QueueState> {
        match &self.backend {
            StateStoreBackend::Json { lock_path, .. } => {
                let lock_file = OpenOptions::new()
                    .read(true)
                    .write(true)
                    .create(true)
                    .truncate(false)
                    .open(lock_path)?;
                lock_file.lock_shared().map_err(into_lock_error)?;
                let result = self.load_validated();
                let unlock = lock_file.unlock();
                if let Err(err) = unlock {
                    tracing::debug!(error = %scrub(&format!("{err:?}")), "snapshot unlock");
                }
                result
            }
            StateStoreBackend::Sqlite(state_dir) => {
                // If we are already inside an exclusive section, reuse
                // its IMMEDIATE transaction. Otherwise open a fresh
                // connection for a read-only snapshot.
                SQLITE_TX_CONN.with(|cell| {
                    if let Some(conn) = cell.borrow().as_ref() {
                        load_validated_sqlite(conn, state_dir)
                    } else {
                        let conn = crate::state::store::open_in(state_dir)?;
                        load_validated_sqlite(&conn, state_dir)
                    }
                })
            }
        }
    }

    /// Startup reconcile pass (v2.0.0).
    /// Fired on EVERY store open from both constructors. Scans the
    /// queue for non-terminal Investigation rows — pre-2.0.0 stores
    /// upgraded in place, or rows admitted during v1.0.0 — and
    /// terminates each one as `Skipped` with a recorded reason: the
    /// work never executed, so `Done` would be dishonest (the
    /// operator-driven [`StateStore::skip`] is the precedent shape).
    ///
    /// Inside one `with_exclusive` section: load, mutate every
    /// affected row, persist once, and emit the audit pair per row
    /// AFTER persist succeeds (`investigation_archived` with
    /// `source=reconcile/startup` honoring the seam contract,
    /// plus `review_migration_terminated_investigation` — the
    /// mandated operator-visible outcome).
    ///
    /// Idempotent by construction: terminated rows are terminal, so a
    /// re-open scans 0 rows. Independent of the migration chain, as
    /// Demands.
    pub fn reconcile_legacy_investigation(&self) -> CaduceusResult<usize> {
        let mut terminated = Vec::new();
        self.with_exclusive(|store| {
            let mut state = store.load_validated()?;
            for entry in state.entries.values_mut() {
                if entry.ticket_type != TicketType::Investigation {
                    continue;
                }
                // Terminal set is exactly {Done, Failed, Skipped}.
                // `AwaitingReview` is NOT terminal and must reconcile.
                let terminal = matches!(entry.phase, Phase::Done | Phase::Failed | Phase::Skipped);
                if terminal {
                    continue;
                }
                // Capture the phase BEFORE mutation so the audit event
                // records what the row actually carried (e.g. `queued`,
                // `in_progress`, `awaiting_review`), not the terminal
                // phase it is about to become.
                let phase_before = entry.phase.as_str().to_string();
                entry.phase = Phase::Skipped;
                entry.last_error = Some(RECONCILE_TERMINATION_REASON.to_string());
                entry.next_attempt_at = None;
                entry.updated_at = Utc::now();
                // Mirror `skip()`: unlink the stale claim file so the
                // reaper does not have to (plan risk checkpoint).
                let digest = display_digest(&entry.key.display_key());
                let claim_path = store.claims_dir.join(format!("{digest}.claim"));
                if claim_path.is_file() {
                    if let Err(err) = fs::remove_file(&claim_path) {
                        tracing::warn!(
                            error = %err,
                            path = %claim_path.display(),
                            "reconcile claim unlink failed; reaper will clean up"
                        );
                    }
                }
                terminated.push((entry.key.clone(), phase_before));
            }
            if terminated.is_empty() {
                return Ok(0);
            }
            store.persist(&state)?;
            // Emit after persist succeeds — the events describe
            // durable state, one pair per terminated row.
            for (key, phase_before) in &terminated {
                emit_investigation_archived(
                    &key.repo,
                    key.number,
                    "reconcile/startup",
                    "terminated",
                );
                emit_review_migration_terminated_investigation(&key.repo, key.number, phase_before);
            }
            Ok(terminated.len())
        })
    }
}
