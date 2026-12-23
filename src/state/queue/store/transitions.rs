use super::super::{
    claim_mismatch, matches_token, unlink_claim_best_effort, update_claim_worktree, ClaimToken,
    FinalizationCheckpoint, Phase, StateStore,
};
use chrono::{DateTime, Utc};

use crate::github::issue::IssueKey;
use crate::infra::error::{CaduceusError, CaduceusResult};

impl StateStore {
    /// Persist a [`FinalizationCheckpoint`] under the matching claim.
    /// The stage field is the durable signal that subsequent ticks
    /// can resume from; the daemon's invariant says "code commit
    /// exists — or before investigation comment — the queue entry
    /// receives a durable FinalizationCheckpoint".
    pub fn save_finalization(
        &self,
        claim: &ClaimToken,
        checkpoint: FinalizationCheckpoint,
    ) -> CaduceusResult<()> {
        self.verify_claim_run_id(claim)?;
        if checkpoint.run_id != claim.run_id {
            return Err(CaduceusError::Queue {
                context: "save_finalization",
                stderr: format!(
                    "checkpoint run_id {:?} does not match claim run_id {:?}",
                    checkpoint.run_id, claim.run_id
                ),
            });
        }
        self.save_finalization_verified(claim, checkpoint)
    }

    /// Persist a checkpoint found during recovery under the currently
    /// valid claim. The checkpoint run ID intentionally remains the
    /// original run ID so future SQLite/result lookups use the durable
    /// recovery cursor rather than the fresh claim ID.
    pub fn save_resumed_finalization(
        &self,
        claim: &ClaimToken,
        checkpoint: FinalizationCheckpoint,
    ) -> CaduceusResult<()> {
        self.verify_claim_run_id(claim)?;
        self.save_finalization_verified(claim, checkpoint)
    }

    fn save_finalization_verified(
        &self,
        claim: &ClaimToken,
        checkpoint: FinalizationCheckpoint,
    ) -> CaduceusResult<()> {
        self.with_exclusive(|store| {
            let mut state = store.load_validated()?;
            let entry = state
                .entries
                .values_mut()
                .find(|e| matches_token(e, claim))
                .ok_or_else(|| claim_mismatch(claim))?;
            entry.finalization = Some(checkpoint.clone());
            entry.updated_at = Utc::now();
            store.persist(&state)?;
            update_claim_worktree(&store.claims_dir, claim, checkpoint.result_path.parent())?;
            Ok(())
        })
    }

    /// Terminal transition for a successful code result.
    pub fn complete(&self, claim: ClaimToken) -> CaduceusResult<()> {
        self.complete_with(claim, Phase::Done)
    }

    /// Terminal transition for a successful dry-run preview. The
    /// entry moves to `Previewed`. (Ticket work was removed in
    /// 3.0/P6-2: leftover `Previewed` entries are terminally
    /// skipped by the tick's disposition sweep rather than
    /// promoted.)
    pub fn complete_preview(&self, claim: ClaimToken) -> CaduceusResult<()> {
        self.complete_with(claim, Phase::Previewed)
    }

    /// Transition an entry to AwaitingReview phase (key-based).
    ///
    /// The daemon calls this after posting the completion comment
    /// on an issue, but before any Done/close transition. The
    /// entry stays visible until the tick's per-tick
    /// disposition sweep terminally skips it (ticket work was
    /// removed in 3.0/P6-2; the PR is left untouched on GitHub
    /// for the operator to merge or close).
    ///
    /// This method is intentionally key-based (not claim-based)
    /// because the entry may not be InProgress when the transition
    /// is applied — the claim lifecycle has already released the
    /// worker's worktree.
    pub fn complete_awaiting_review(&self, key: &IssueKey) -> CaduceusResult<()> {
        self.with_exclusive(|store| {
            let mut state = store.load_validated()?;
            let target = key.display_key();
            let entry = state
                .entries
                .values_mut()
                .find(|e| e.key.display_key() == target)
                .ok_or_else(|| CaduceusError::Queue {
                    context: "complete_awaiting_review",
                    stderr: format!("no entry for {target}"),
                })?;
            entry.phase = Phase::AwaitingReview;
            entry.updated_at = Utc::now();
            store.persist(&state)?;
            Ok(())
        })
    }

    /// Route an AwaitingReview entry to NeedsAttention with a
    /// diagnostic reason (e.g. PR was closed without merging).
    pub fn route_to_needs_attention(&self, key: &IssueKey, reason: &str) -> CaduceusResult<()> {
        self.with_exclusive(|store| {
            let mut state = store.load_validated()?;
            let target = key.display_key();
            let entry = state
                .entries
                .values_mut()
                .find(|e| e.key.display_key() == target)
                .ok_or_else(|| CaduceusError::Queue {
                    context: "route_to_needs_attention",
                    stderr: format!("no entry for {target}"),
                })?;
            if entry.phase != Phase::AwaitingReview {
                return Err(CaduceusError::Queue {
                    context: "route_to_needs_attention",
                    stderr: format!(
                        "entry {target} is {:?}, must be AwaitingReview",
                        entry.phase
                    ),
                });
            }
            entry.phase = Phase::NeedsAttention;
            entry.last_error = Some(reason.to_string());
            entry.updated_at = Utc::now();
            store.persist(&state)?;
            Ok(())
        })
    }

    /// Crate-private, phase-gate-free transition to `NeedsAttention`
    /// for terminal refuse-to-operate blocks. The caller (the
    /// Terminal dispatch in `handle_infra_or_retry`) is responsible
    /// for ensuring the entry is genuinely stuck.
    pub(crate) fn route_to_needs_attention_unchecked(
        &self,
        key: &IssueKey,
        reason: &str,
        recovery_hint: &str,
        source: &str,
    ) -> CaduceusResult<()> {
        self.with_exclusive(|store| {
            let mut state = store.load_validated()?;
            let target = key.display_key();
            let entry = state
                .entries
                .values_mut()
                .find(|e| e.key.display_key() == target)
                .ok_or_else(|| CaduceusError::Queue {
                    context: "route_to_needs_attention_unchecked",
                    stderr: format!("no entry for {target}"),
                })?;
            entry.phase = Phase::NeedsAttention;
            entry.last_error = Some(reason.to_string());
            entry.blocked_source = Some(source.to_string());
            entry.blocked_recovery_hint = Some(recovery_hint.to_string());
            entry.next_attempt_at = None;
            entry.last_run_id = None;
            entry.updated_at = Utc::now();
            store.persist(&state)?;
            Ok(())
        })
    }

    /// Transition an AwaitingReview entry to Done because the PR
    /// was merged. Only succeeds when the current phase is
    /// [`Phase::AwaitingReview`]; returns an error otherwise.
    pub fn resolve_awaiting_review_as_done(&self, key: &IssueKey) -> CaduceusResult<()> {
        self.with_exclusive(|store| {
            let mut state = store.load_validated()?;
            let target = key.display_key();
            let entry = state
                .entries
                .values_mut()
                .find(|e| e.key.display_key() == target)
                .ok_or_else(|| CaduceusError::Queue {
                    context: "resolve_awaiting_review_as_done",
                    stderr: format!("no entry for {target}"),
                })?;
            if entry.phase != Phase::AwaitingReview {
                return Err(CaduceusError::Queue {
                    context: "resolve_awaiting_review_as_done",
                    stderr: format!(
                        "entry {target} is {:?}, must be AwaitingReview",
                        entry.phase
                    ),
                });
            }
            entry.phase = Phase::Done;
            entry.updated_at = Utc::now();
            store.persist(&state)?;
            Ok(())
        })
    }

    /// Retry-or-fail terminal transition. With ``budget`` total
    /// allowed attempts the convention is: attempts 1..budget-1
    /// return to ``Queued`` with ``next_attempt_at = now +
    /// retry_backoff_seconds``; attempt ``budget`` transitions to
    /// ``Failed``.
    ///
    /// Returns the new phase so callers can log without re-reading
    /// state.
    pub fn retry_or_fail(
        &self,
        claim: ClaimToken,
        error: &str,
        budget: u32,
    ) -> CaduceusResult<Phase> {
        if budget == 0 {
            return Err(CaduceusError::Config(
                "retry_or_fail budget must be > 0".to_string(),
            ));
        }
        self.with_exclusive(|store| {
            let mut state = store.load_validated()?;
            let entry = state
                .entries
                .values_mut()
                .find(|e| matches_token(e, &claim))
                .ok_or_else(|| claim_mismatch(&claim))?;
            entry.attempts = entry.attempts.saturating_add(1);
            entry.last_error = Some(error.to_string());
            entry.last_run_id = None;
            if entry.attempts >= budget {
                entry.phase = Phase::Failed;
                entry.next_attempt_at = None;
            } else {
                entry.phase = Phase::Queued;
                entry.next_attempt_at = Some(Utc::now() + chrono::Duration::seconds(300));
            }
            entry.updated_at = Utc::now();
            let phase = entry.phase;
            store.persist(&state)?;
            // The phase is now durable; unlink the claim file but
            // report (don't roll back) if the unlink fails — the
            // reaper repairs orphan claim files idempotently.
            unlink_claim_best_effort(&store.claims_dir, &claim);
            Ok(phase)
        })
    }

    /// Re-queue for non-attempt-counted reasons: rate-limit
    /// observations, GitHub transport failures, operator-cancel,
    /// local I/O. Does NOT increment `attempts`; sets
    /// `next_attempt_at` to the supplied timestamp.
    pub fn requeue_infrastructure(
        &self,
        claim: ClaimToken,
        error: &str,
        not_before: DateTime<Utc>,
    ) -> CaduceusResult<()> {
        self.with_exclusive(|store| {
            let mut state = store.load_validated()?;
            let entry = state
                .entries
                .values_mut()
                .find(|e| matches_token(e, &claim))
                .ok_or_else(|| claim_mismatch(&claim))?;
            entry.phase = Phase::Queued;
            entry.last_error = Some(error.to_string());
            entry.last_run_id = None;
            entry.next_attempt_at = Some(not_before);
            entry.updated_at = Utc::now();
            store.persist(&state)?;
            unlink_claim_best_effort(&store.claims_dir, &claim);
            Ok(())
        })
    }

    /// Operator-driven skip. The reason is recorded on the entry
    /// (overwriting any prior `last_error`).
    pub fn skip(&self, claim: ClaimToken, reason: &str) -> CaduceusResult<()> {
        self.with_exclusive(|store| {
            let mut state = store.load_validated()?;
            let entry = state
                .entries
                .values_mut()
                .find(|e| matches_token(e, &claim))
                .ok_or_else(|| claim_mismatch(&claim))?;
            entry.phase = Phase::Skipped;
            entry.last_error = Some(reason.to_string());
            entry.last_run_id = None;
            entry.next_attempt_at = None;
            entry.updated_at = Utc::now();
            store.persist(&state)?;
            unlink_claim_best_effort(&store.claims_dir, &claim);
            Ok(())
        })
    }

    /// Terminal operator-visible skip for issue entries left over
    /// from the deleted ticket path (Phase 6 P6-2, #956). Key-based
    /// because the entries may be unclaimed (`Queued`), claimed by a
    /// dead incarnation (`InProgress`), dry-run `Previewed`, or
    /// parked in `AwaitingReview`. Only non-terminal phases
    /// transition; returns `Ok(true)` when this call performed the
    /// transition. The `reason` overwrites `last_error` (what
    /// `caduceus status` surfaces). Any on-disk claim file is left
    /// for the stale-claim reaper on the next tick.
    pub fn skip_issue_entry_terminal(&self, key: &IssueKey, reason: &str) -> CaduceusResult<bool> {
        self.with_exclusive(|store| {
            let mut state = store.load_validated()?;
            let target = key.display_key();
            let entry = state
                .entries
                .values_mut()
                .find(|e| e.key.display_key() == target)
                .ok_or_else(|| CaduceusError::Queue {
                    context: "skip_issue_entry_terminal",
                    stderr: format!("no entry for {target}"),
                })?;
            if matches!(
                entry.phase,
                Phase::Done | Phase::Failed | Phase::Skipped | Phase::NeedsAttention
            ) {
                return Ok(false);
            }
            entry.phase = Phase::Skipped;
            entry.last_error = Some(reason.to_string());
            entry.last_run_id = None;
            entry.next_attempt_at = None;
            entry.updated_at = Utc::now();
            store.persist(&state)?;
            Ok(true)
        })
    }
}
