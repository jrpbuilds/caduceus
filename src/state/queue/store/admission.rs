use super::super::{
    acquire_next_locked, claim_mismatch, matches_token, update_claim_worktree, ClaimToken,
    ClaimedEntry, EnqueueOutcome, Phase, QueueEntry, StateStore, TicketType,
};
use std::path::Path;

use chrono::{DateTime, Utc};

use crate::github::issue::IssueKey;
use crate::infra::error::{CaduceusError, CaduceusResult};
use crate::runtime::audit::INVESTIGATION_ADMISSION_REJECTED_EVENT;

impl StateStore {
    /// Insert a new queue entry, no-op against an existing entry,
    /// or — when dry-run is disabled and the existing entry is
    /// `Previewed` — promote it to `Queued`. See
    /// [`EnqueueOutcome`].
    ///
    /// Investigation admission is REJECTED in v2.0.0:
    /// the label polling that fed Investigation admissions was
    /// removed, and this store-level guard is the defense in depth —
    /// no store, backend, or code path can admit a new Investigation
    /// entry. Surviving pre-2.0.0 / v1.0.0-era rows still parse and load (see
    /// `reconcile_legacy_investigation`).
    pub fn enqueue(
        &self,
        key: &IssueKey,
        ticket_type: TicketType,
        dry_run: bool,
    ) -> CaduceusResult<EnqueueOutcome> {
        key.validate()?;
        if ticket_type == TicketType::Investigation {
            tracing::warn!(
                target: "caduceus",
                event = INVESTIGATION_ADMISSION_REJECTED_EVENT,
                repo = %key.repo,
                issue = key.number,
                "investigation admission rejected: the ticket type was removed; \
                 use auto_review or a code ticket"
            );
            return Err(CaduceusError::Queue {
                context: "investigation-admission-rejected",
                stderr: format!(
                    "investigation tickets were removed; \
                     admission rejected for {key} — re-file as auto_review or code"
                ),
            });
        }
        self.with_exclusive(|store| {
            let mut state = store.load_validated()?;
            let now = Utc::now();
            let outcome = match state.entry_mut(key) {
                Some(existing) => {
                    if existing.phase == Phase::Previewed && !dry_run {
                        existing.phase = Phase::Queued;
                        existing.next_attempt_at = None;
                        existing.updated_at = now;
                        EnqueueOutcome::Promoted
                    } else {
                        EnqueueOutcome::AlreadyPresent
                    }
                }
                None => {
                    let entry = QueueEntry {
                        key: key.clone(),
                        phase: Phase::Queued,
                        ticket_type,
                        attempts: 0,
                        last_error: None,
                        last_run_id: None,
                        next_attempt_at: None,
                        finalization: None,
                        queued_at: now,
                        updated_at: now,
                        generation: 1,
                        blocked_source: None,
                        blocked_recovery_hint: None,
                    };
                    state.entries.insert(key.display_key(), entry);
                    EnqueueOutcome::Inserted
                }
            };
            store.persist(&state)?;
            Ok(outcome)
        })
    }

    /// Atomically claim the oldest queued entry whose
    /// `next_attempt_at` is in the past or `None`. The returned
    /// [`ClaimedEntry`] carries both the entry and the
    /// [`ClaimToken`] every later transition must present.
    ///
    /// `None` is returned when no eligible entry exists. The
    /// contract for crash-safety is: the claim file is created
    /// first (with `O_CREAT`/`O_EXCL`), then the queue is rewritten
    /// to mark the entry as `InProgress`. If the queue rewrite
    /// fails, the new claim is removed so the entry can be
    /// re-claimed. If two acquires race on the same entry the
    /// second one tries the next FIFO entry rather than surfacing
    /// a hard error.
    pub fn acquire_next(
        &self,
        run_id: &str,
        pid: u32,
        now: DateTime<Utc>,
    ) -> CaduceusResult<Option<ClaimedEntry>> {
        let token_claims_dir = self.claims_dir.clone();
        let token_run_id = run_id.to_string();
        self.with_exclusive(|store| {
            acquire_next_locked(store, &token_claims_dir, &token_run_id, pid, now)
        })
    }

    /// Persist a worktree path on the matching claim. Returns an
    /// error if the token does not match the current `last_run_id`
    /// of the entry — a worker that restarts with a stale claim
    /// must not be able to overwrite a fresh worktree path.
    pub fn set_worktree(&self, claim: &ClaimToken, path: &Path) -> CaduceusResult<()> {
        self.verify_claim_run_id(claim)?;
        self.with_exclusive(|store| {
            let mut state = store.load_validated()?;
            let entry = state
                .entries
                .values_mut()
                .find(|e| matches_token(e, claim))
                .ok_or_else(|| claim_mismatch(claim))?;
            entry.updated_at = Utc::now();
            // The queue record itself doesn't carry a worktree
            // path (worktree lives on disk under the worker-home
            // area); updating last_run_id and last_error-free
            // updated_at is sufficient for the audited record. The
            // claim file is updated separately below.
            store.persist(&state)?;
            // Update the claim file to record the worktree path.
            // Re-read the existing file rather than overwrite, so
            // a previously-saved worktree path survives if the
            // token raced against a second set_worktree call.
            update_claim_worktree(&store.claims_dir, claim, Some(path))?;
            Ok(())
        })
    }
}
