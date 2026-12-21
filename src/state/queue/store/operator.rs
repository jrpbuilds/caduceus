use super::super::{
    display_digest, FinalizationCheckpoint, Phase, RemoveOutcome, ResetOutcome, StateStore,
};
use chrono::Utc;

use crate::github::issue::IssueKey;
use crate::infra::error::{CaduceusError, CaduceusResult};

impl StateStore {
    /// Operator-driven reset for a `Failed` or `Skipped` entry.
    /// Returns the entry to `Queued` with `attempts=0`, no
    /// `last_error`, no `last_run_id`, and `next_attempt_at=None`.
    /// Refuses to operate on a `Queued`/`InProgress`/`Previewed`
    /// entry; refuses if an active claim file exists for the
    /// entry's digest.
    ///
    /// `clear_finalization` controls the
    /// `--force-finalization-reset` flag: by default the
    /// `FinalizationCheckpoint` is preserved (so a follow-up
    /// tick resumes from the saved branch/PR), and only the
    /// run-tracking fields are cleared. With
    /// `clear_finalization=true`, the checkpoint is dropped —
    /// the caller is responsible for surfacing the branch/PR
    /// to the operator and never deletes the remote branch or
    /// PR itself.
    pub fn reset_entry(
        &self,
        key: &IssueKey,
        clear_finalization: bool,
    ) -> CaduceusResult<ResetOutcome> {
        self.with_exclusive(|store| {
            let mut state = store.load_validated()?;
            // Compare by display_key (lowercase) rather than
            // the raw IssueKey — the on-disk map key is
            // lowercased on every write, and an operator who
            // types `OWNER/Repo#1` should still find the entry.
            let target = key.display_key();
            let entry = state
                .entries
                .values_mut()
                .find(|e| e.key.display_key() == target)
                .ok_or_else(|| CaduceusError::Queue {
                    context: "reset",
                    stderr: format!("no entry for {target}"),
                })?;
            // The contract only allows resetting `Failed` or
            // `Skipped`. Anything else (including `Done` and
            // `InProgress`) is an explicit operator error.
            match entry.phase {
                Phase::Failed | Phase::Skipped | Phase::NeedsAttention => {}
                other => {
                    return Err(CaduceusError::Queue {
                        context: "reset",
                        stderr: format!(
                            "refusing to reset entry {}: phase is {:?}, must be Failed or Skipped",
                            key.display_key(),
                            other
                        ),
                    });
                }
            }
            // Refuse if an active claim file exists. The reaper
            // would clean it up on the next tick, but an active
            // claim indicates a live worker and the operator
            // must not silently invalidate it.
            let digest = display_digest(&key.display_key());
            let claim_path = store.claims_dir.join(format!("{digest}.claim"));
            if claim_path.is_file() {
                return Err(CaduceusError::Queue {
                    context: "reset",
                    stderr: format!(
                        "refusing to reset entry {}: active claim file exists",
                        key.display_key()
                    ),
                });
            }
            // Capture the checkpoint before we drop it so the
            // caller can report the branch/PR.
            let dropped_checkpoint = if clear_finalization {
                entry.finalization.take()
            } else {
                None
            };
            entry.phase = Phase::Queued;
            entry.attempts = 0;
            entry.last_error = None;
            entry.last_run_id = None;
            entry.next_attempt_at = None;
            entry.blocked_source = None;
            entry.blocked_recovery_hint = None;
            entry.updated_at = Utc::now();
            store.persist(&state)?;
            Ok(ResetOutcome {
                cleared_finalization: clear_finalization,
                dropped_checkpoint,
            })
        })
    }

    /// Look up a `FinalizationCheckpoint` for an entry. Used by
    /// the queue-reset CLI to surface the branch/PR in
    /// `--force-finalization-reset` reports.
    pub fn finalization_for(
        &self,
        key: &IssueKey,
    ) -> CaduceusResult<Option<FinalizationCheckpoint>> {
        let snap = self.snapshot()?;
        Ok(snap.entry(key).and_then(|e| e.finalization.clone()))
    }

    /// Create a new generation for an entry: increment generation,
    /// reset phase to `Queued`, and clear run-tracking fields.
    pub fn reprocess_entry(&self, key: &IssueKey) -> CaduceusResult<()> {
        self.with_exclusive(|store| {
            let mut state = store.load_validated()?;
            let target = key.display_key();
            let entry = state
                .entries
                .values_mut()
                .find(|e| e.key.display_key() == target)
                .ok_or_else(|| CaduceusError::Queue {
                    context: "reprocess",
                    stderr: format!("no entry for {target}"),
                })?;
            // Refuse to reprocess entries awaiting human review — the
            // operator must inspect and resolve the PR status first.
            if entry.phase == Phase::AwaitingReview {
                return Err(CaduceusError::Queue {
                    context: "reprocess",
                    stderr: format!(
                        "refusing to reprocess entry {target}: phase is AwaitingReview, \
  human review must complete first"
                    ),
                });
            }
            entry.phase = Phase::Queued;
            entry.attempts = 0;
            entry.last_error = None;
            entry.last_run_id = None;
            entry.next_attempt_at = None;
            entry.blocked_source = None;
            entry.blocked_recovery_hint = None;
            entry.generation = entry.generation.saturating_add(1);
            entry.updated_at = Utc::now();
            store.persist(&state)?;
            Ok(())
        })
    }

    /// Operator-driven removal of a queue entry.
    ///
    /// The entry is dropped from the queue entirely. The worktree,
    /// claim file (if any), remote branch, and pull request are
    /// intentionally NOT touched — they are left for the reaper /
    /// `worktree-gc`, and the remote state is never modified under
    /// any flag.
    ///
    /// Phase guard: by default (`force = false`) an entry in
    /// `InProgress`, `AwaitingReview`, or `Done` is refused because
    /// those phases represent live or externally-visible work.
    /// `force = true` relaxes ONLY the phase guard.
    ///
    /// Active-claim guard: the claim-file check is NEVER relaxable —
    /// an entry with a live claim file is refused even with `force`.
    /// If a future change elsewhere relaxes the claim-file invariant
    /// (e.g. makes the claim file optional during a tick), this
    /// method must be updated in lockstep, because a concurrent tick
    /// could otherwise have an in-flight worker for the removed
    /// entry.
    ///
    /// Returns [`RemoveOutcome`] carrying the removed display key,
    /// the phase before removal (stable snake_case string), and the
    /// finalization checkpoint that was dropped with the entry so
    /// the caller can surface the branch / PR to the operator.
    pub fn remove_entry(&self, key: &IssueKey, force: bool) -> CaduceusResult<RemoveOutcome> {
        self.with_exclusive(|store| {
            let mut state = store.load_validated()?;
            // Compare by display_key (lowercase) rather than
            // the raw IssueKey — the on-disk map key is
            // lowercased on every write, and an operator who
            // types `OWNER/Repo#1` should still find the entry.
            let target = key.display_key();
            let entry = state
                .entries
                .values_mut()
                .find(|e| e.key.display_key() == target)
                .ok_or_else(|| CaduceusError::Queue {
                    context: "remove",
                    stderr: format!("no entry for {target}"),
                })?;
            // Phase guard. `--force` relaxes ONLY this guard; the
            // active-claim guard below is never relaxable.
            if !force {
                match entry.phase {
                    Phase::InProgress | Phase::AwaitingReview | Phase::Done => {
                        return Err(CaduceusError::Queue {
                            context: "remove",
                            stderr: format!(
                                "refusing to remove entry {}: phase is {:?}; use --force to override",
                                key.display_key(),
                                entry.phase
                            ),
                        });
                    }
                    _ => {}
                }
            }
            // Refuse if an active claim file exists. The reaper
            // would clean it up on the next tick, but an active
            // claim indicates a live worker and the operator
            // must not silently invalidate it. Unlike the phase
            // guard, this check is not relaxable.
            let digest = display_digest(&key.display_key());
            let claim_path = store.claims_dir.join(format!("{digest}.claim"));
            if claim_path.is_file() {
                return Err(CaduceusError::Queue {
                    context: "remove",
                    stderr: format!(
                        "refusing to remove entry {}: active claim file exists",
                        key.display_key()
                    ),
                });
            }
            // Capture the outcome before the entry is dropped so
            // the caller can report the phase and any checkpoint
            // (the remote branch / PR are never deleted).
            let outcome = RemoveOutcome {
                key: target.clone(),
                phase: entry.phase.as_str().to_string(),
                dropped_checkpoint: entry.finalization.clone(),
            };
            state.entries.remove(&target);
            store.persist(&state)?;
            Ok(outcome)
        })
    }
}
