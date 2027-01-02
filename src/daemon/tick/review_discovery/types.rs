//! Core discovery types: held SHAs, row decisions, tick counters.

// Core types (contract)

/// What discovery holds for one `(repo, pr)`: the head SHAs of
/// ACTIVE queue entries, the completed-review pointer, terminal
/// queue entries' head SHAs, and (when the CI gate is on) SHAs
/// already rejected for red CI.
///
/// Public so integration tests can build the dedup fixtures
/// (`classify_discovery_row_for_tests`); no behaviour surface.
#[derive(Clone, Debug)]
pub struct HeldShas {
    /// Active (`Queued`/`InProgress`) queue entries' head SHAs.
    pub active: Vec<String>,
    /// `ReviewState.last_reviewed_head_sha` of the completed review.
    pub last_reviewed: Option<String>,
    /// Terminal (`Failed`/`NeedsAttention`/`Skipped`) queue
    /// entries' head SHAs: same-SHA rows dedup, a moved head
    /// admits with the terminal SHA as the stale observation.
    pub terminal: Vec<String>,
    /// Head SHAs recorded in `review_ci_rejections`.
    /// Empty when `require_ci_pass` is false.
    pub ci_rejected: Vec<String>,
}

/// One row's verdict. `Ineligible` and `Malformed` carry NO
/// event; `SkipDraft` / `SkipFork` / `SkipAlreadyComplete` carry
/// their events at the emit site.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RowAction {
    /// Admit (subject to the tick-wide budget).
    Admit,
    /// Draft + `draft_pull_requests: false` -> `review_skipped_draft`.
    SkipDraft,
    /// Fork gate failed -> existing `emit_fork_gate_skip`.
    SkipFork { head_repo: Option<String> },
    /// Fork gate failed BUT `fork_policy` allows the fork -> admit
    /// through the quarantine fetch path.
    AdmitFork { head_repo: String },
    /// Dedup hit -> `review_skipped_already_complete`.
    SkipAlreadyComplete,
    /// Head is durably CI-rejected but not otherwise held. A SHA's
    /// check runs mutate on rerun, so the rejection is re-checked
    /// at the CI gate: cleared and admitted once the rollup is no
    /// longer Failure, retained while it stays red.
    RecheckCi,
    /// Closed / merged - never admitted, NO event.
    Ineligible,
    /// Unreadable wire row - log-only, NO event (defines no
    /// malformed-row event; mirrors `IssuePollDiagnostic::Malformed`).
    Malformed { reason: String },
}

/// One row's decision.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RowDecision {
    pub action: RowAction,
    /// `(previous_sha, observed_sha)` when the PR's held SHA moved.
    pub stale: Option<(String, String)>,
    /// Observed head SHA when readable.
    pub head_sha: String,
    pub base_sha: String,
    pub base_ref: String,
}

/// Tick-wide discovery counters (log at step end).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ReviewDiscoveryStats {
    pub repos_polled: u32,
    pub discovered: u32,
    pub admitted: u32,
    pub skipped_draft: u32,
    pub skipped_fork: u32,
    pub skipped_already_complete: u32,
    pub skipped_ci_failed: u32,
    pub ci_lookup_failed: u32,
    pub ineligible: u32,
    pub malformed: u32,
    pub stale_observed: u32,
    pub skipped_unavailable_sha: u32,
    pub failed_admissions: u32,
    pub failed_repos: u32,
    /// Watched repos skipped because the `repository_pr_surface`
    /// circuit is open (PRs-disabled / gone / access lost). Distinct
    /// from `failed_repos` so a permanent exclusion does not mask a
    /// new per-tick failure.
    pub repos_circuit_open: u32,
    pub budget_exhausted: bool,
    pub pruned_ci_rejections: u32,
}
