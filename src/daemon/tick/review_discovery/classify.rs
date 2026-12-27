//! Pure per-row eligibility classifier (no I/O, no logging).

use crate::infra::config::ReviewConfig;

use super::types::{HeldShas, RowAction, RowDecision};

// Pure eligibility classifier - no I/O, no logging, never
// panics on any wire shape; mirrors classify_fork's contract)

/// Classify one `/pulls` row through the eligibility order:
/// malformed -> closed/merged -> draft -> dedup -> fork ->
/// stale-observe -> admit. Pure: no I/O, no logging, never panics.
///
/// Public via [`classify_discovery_row_for_tests`] (the integration
/// seam); production callers use this directly.
pub(crate) fn classify_discovery_row(
    row: &crate::github::pr::PullRequestDetail,
    ar: &ReviewConfig,
    held: &HeldShas,
) -> RowDecision {
    // 2. Malformed rows (step 2): missing identity or SHA context.
    let Some(_) = row.number else {
        return malformed("missing number");
    };
    let Some(base) = row.base.as_ref() else {
        return malformed("missing base");
    };
    let Some(base_sha) = base.sha.as_deref() else {
        return malformed("missing base.sha");
    };
    let Some(base_ref) = base.ref_name.as_deref() else {
        return malformed("missing base.ref");
    };
    let Some(head) = row.head.as_ref() else {
        return malformed("missing head");
    };
    let Some(head_sha) = head.sha.as_deref() else {
        return malformed("missing head.sha");
    };
    if head_sha.is_empty() || base_sha.is_empty() {
        return malformed("empty SHA");
    }

    // 3. Closed / merged rows are never admitted - NO event.
    if row.state.as_deref() != Some("open") || row.merged == Some(true) {
        return RowDecision {
            action: RowAction::Ineligible,
            stale: None,
            head_sha: head_sha.to_string(),
            base_sha: base_sha.to_string(),
            base_ref: base_ref.to_string(),
        };
    }

    // 4. Draft gate: `review_skipped_draft` unless the
    //    operator opted in.
    if row.draft && !ar.draft_pull_requests {
        return RowDecision {
            action: RowAction::SkipDraft,
            stale: None,
            head_sha: head_sha.to_string(),
            base_sha: base_sha.to_string(),
            base_ref: base_ref.to_string(),
        };
    }

    // 5. Dedup: the exact `(repo, pr, head_sha)` is already active
    //    in the queue, already reviewed, or terminally failed ->
    //    `review_skipped_already_complete` (pointer + active +
    //    terminal dedup; history is never consulted). Evaluated
    //    before the fork gate so an already-held fork head skips
    //    instead of re-admitting through quarantine every poll.
    //    A CI-rejected head is NOT deduped here: check runs for a
    //    SHA mutate on rerun, so a durable rejection must not
    //    short-circuit before the CI gate. It routes to
    //    `RecheckCi`, which re-fetches the rollup at the gate and
    //    clears the record once the head is no longer red.
    let already_held = held.active.iter().any(|sha| sha == head_sha)
        || held.last_reviewed.as_deref() == Some(head_sha)
        || held.terminal.iter().any(|sha| sha == head_sha);
    if already_held {
        return RowDecision {
            action: RowAction::SkipAlreadyComplete,
            stale: None,
            head_sha: head_sha.to_string(),
            base_sha: base_sha.to_string(),
            base_ref: base_ref.to_string(),
        };
    }

    // Stale source for admissions below: the first held SHA that
    // differs from the observed head, in active -> last_reviewed
    // -> terminal order. A new head after a terminal failure
    // therefore admits with the failed SHA as the observation.
    let stale = held
        .active
        .iter()
        .chain(held.last_reviewed.iter())
        .chain(held.terminal.iter())
        .find(|sha| sha.as_str() != head_sha)
        .map(|previous| (previous.clone(), head_sha.to_string()));

    // 6. Fork gate (default contract): every non-SameRepo
    //    verdict skips with the existing event; `head.repo: null`
    //    (deleted head branch) lands here as `HeadRepoMissing`. When
    //    the gate DENIES but the BASE (watched) repo is
    //    in `fork_policy.allow_fork_prs`, the row admits through the
    //    quarantine path instead (`RowAction::AdmitFork`). The
    //    allow-list names WATCHED BASE repo slugs — the fork's head
    //    repo identity is attacker-controlled and never consulted for
    //    the policy decision, only for the `AdmitFork` payload. The
    //    gate itself stays pure and unchanged.
    let fork = crate::github::fork_gate::classify_fork(row);
    if !fork.passes() {
        let head_repo = fork.head_repo_identity().map(str::to_string);
        let base_identity = row
            .base
            .as_ref()
            .and_then(|b| b.repo.as_ref())
            .and_then(|r| r.full_name.as_deref());
        let base_allowed = base_identity.is_some_and(|identity| {
            ar.fork_policy
                .as_ref()
                .is_some_and(|p| p.is_allowed(identity))
        });
        if let Some(head_repo) = head_repo.as_deref() {
            if base_allowed {
                return RowDecision {
                    action: RowAction::AdmitFork {
                        head_repo: head_repo.to_string(),
                    },
                    stale,
                    head_sha: head_sha.to_string(),
                    base_sha: base_sha.to_string(),
                    base_ref: base_ref.to_string(),
                };
            }
        }
        return RowDecision {
            action: RowAction::SkipFork { head_repo },
            stale: None,
            head_sha: head_sha.to_string(),
            base_sha: base_sha.to_string(),
            base_ref: base_ref.to_string(),
        };
    }

    // 6b. CI-rejected head (and nothing else held): recheck at the
    //     CI gate instead of admitting blind or skipping forever.
    if held.ci_rejected.iter().any(|sha| sha == head_sha) {
        return RowDecision {
            action: RowAction::RecheckCi,
            stale: None,
            head_sha: head_sha.to_string(),
            base_sha: base_sha.to_string(),
            base_ref: base_ref.to_string(),
        };
    }

    // 7. Stale observation: ANY other held SHA differs from the
    //    observed head -> emit once at the emit site and CONTINUE -
    //    the observed head is itself genuinely new and admits now.

    // 8. Admit (budget permitting at the caller).
    RowDecision {
        action: RowAction::Admit,
        stale,
        head_sha: head_sha.to_string(),
        base_sha: base_sha.to_string(),
        base_ref: base_ref.to_string(),
    }
}

fn malformed(reason: &str) -> RowDecision {
    RowDecision {
        action: RowAction::Malformed {
            reason: reason.to_string(),
        },
        stale: None,
        head_sha: String::new(),
        base_sha: String::new(),
        base_ref: String::new(),
    }
}
