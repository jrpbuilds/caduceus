//! Resume-safe review publication finalizer (—
//! `docs/architecture/auto-review.md`;).
//!
//! The finalizer owns the publication FSM
//! `Pending → Publishing → Published | FailedRetryable` for the sticky
//! PR comment. The canonical [`crate::review::ReviewResult`] is durable
//! in review history **before any GitHub call**; publication is
//! presentation only. A restart mid-publish resumes from the persisted
//! `publication_state` — the model is NEVER re-run because publication
//! failed (AC1).
//!
//! # FSM step (`finalize_review`)
//!
//! 1. Generation guard: a completing run whose generation is
//!    older than the current `ReviewState.review_generation` is
//!    suppressed — recorded in history only, never published
//!    (`review_publication_suppressed_stale_generation`, AC2). The
//!    suppression is a non-transition: the current generation owns the
//!    presentation.
//! 2. Pre-state guards: `Published` → already final; `FailedRetryable`
//!    with a future `next_publish_at` → retry not yet due. No write, no
//!    GitHub call.
//! 3. Claim: `Pending|FailedRetryable|Publishing → Publishing` with
//!    `publication_attempt_count += 1`, persisted via
//!    `ReviewStore::save_review_state`. The store rejects
//!    generation-regressing writes, so a newer admission winning the
//!    race surfaces as `StateCorrupt` → `SkipConcurrent` (the CAS IS the
//!    generation guard).
//! 4. Publish via [`crate::review::sticky_comment::publish`] with the PR
//!    lifecycle from `poll_pr_merge_status` (gone-states A–D).
//! 5. Terminal save: success → `Published` (+ sticky comment id);
//!    retryable error → `FailedRetryable` with persisted exponential
//!    backoff (`next_publish_at`, `last_publish_error`); gone-states
//!    B/C/D and suppression → finalized-without-publication (see
//!    Terminal classification below).
//!
//! Schema refusals (unknown `schema_version` peek or unparseable
//! blob, #515) ride the retryable path: claim → `FailedRetryable`
//! with backoff, no GitHub call; a binary that later knows the
//! version publishes the row normally (self-heal).
//!
//! # Terminal classification (plan, Option 2)
//!
//! The publication enum has no `Skipped`/`FailedNonRetryable` variant
//! (deliberate — the issue's scope does not add states). Permanently
//! unpublishable outcomes (PR-404, closed-unmerged, merged under
//! cancel-on-merge, stale-generation, non-success result) finalize as
//! `publication_state:= Published` — "finalization complete, nothing
//! to show" — with the reason recorded in `last_publish_error`
//! (`pr_not_found`, `closed_unmerged`, `merged`,
//! `suppressed_stale_generation`, `no_publishable_result`). Chosen over
//! leaving the row at `Publishing` because the due-scan is
//! history-driven: a `Publishing` row with no pending terminal save is
//! precisely the crash-recovery case, and the two must not be
//! confusable.
//!
//! # Crash recovery (AC5)
//!
//! `publication_state` IS the resume checkpoint: the poll re-enters any
//! non-terminal row whose retry debt elapsed (`Publishing` with no
//! backoff = a crashed claim). Re-publication is idempotent: the sticky
//! comment is byte-identical (`Unchanged`), and a create whose id
//! was never persisted self-heals via marker adoption
//! ([`crate::review::sticky_comment::find_sticky_comment_by_marker`]).
//! A crash after publish but before the terminal save therefore never
//! duplicates the comment. Each poll first reconciles such strands:
//! `Publishing` becomes `FailedRetryable` due immediately with the
//! interrupted terminal outcome, and a passed verdict unpublished
//! past [`STALE_PENDING_THRESHOLD_SECS`] raises the stale signal.
//!
//! # Boundaries
//!
//! - Dispatch routing / skip routing is: the tick's poll step
//!   (`daemon::tick::review_finalize_step`) scans the store; will
//!   own completion-driven wakeups.
//! - Single-daemon assumption: concurrent daemons are bounded by the
//!   CAS idempotency (worst case a wasted API call, never a
//!   duplicate comment), but scheduling is not coordinated.
//! - `enqueue_review` re-arms publication on a new admission: bumping
//!   `review_generation` resets `publication_state` to `Pending` (and
//!   clears the stale publication-retry debt) so the next generation's
//!   completion can publish. Without the reset, a `Published` row from
//!   generation N would permanently block generation N+1.

use chrono::{DateTime, Utc};
use tracing::{info, warn};

use crate::github::merge_detect::{poll_pr_merge_status, MergeStatus};
use crate::github::Client;
use crate::infra::config::{Config, PublicationMode};
use crate::infra::error::{CaduceusError, CaduceusResult};
use crate::review::check_lane::{
    apply_record_intent, render_finding_lines_v1, render_finding_lines_v3,
    run_lane_pass_after_sticky, seed_spend_footer, LaneContext, LaneSeed,
};
use crate::review::check_outcome::{derive_check_outcome, derive_check_outcome_v1};
use crate::review::sticky_comment::{
    publish, publish_v3, RenderInput, RenderInputV3, StickyOutcome,
};
use crate::review::{
    parse_review_result, parse_review_result_any, PublicationState, RepositoryId, ReviewState,
    Verdict, MAX_PUBLISH_ERROR_BYTES, REVIEW_SCHEMA_VERSION, REVIEW_SCHEMA_VERSION_V2,
    REVIEW_SCHEMA_VERSION_V3,
};
use crate::state::review::ReviewStore;

// Events (owned by)

/// Finalizer event: the publication attempt began (after the
/// claim, before any GitHub call).
pub const EVENT_PUBLISH_STARTED: &str = "review_publish_started";
/// Finalizer event: the sticky comment was published or
/// idempotently confirmed.
pub const EVENT_PUBLISHED: &str = "review_published";
/// Finalizer event: publication failed with persisted backoff.
pub const EVENT_PUBLISH_FAILED_RETRYABLE: &str = "review_publish_failed_retryable";
/// Terminal outcome for an attempt interrupted before its outcome
/// was persisted; emitted when the strand is reconciled.
pub const EVENT_PUBLISH_INTERRUPTED: &str = "review_publish_interrupted";
/// A passed verdict has stayed unpublished past the stale
/// threshold; `pending_age_seconds` carries the durable age.
pub const EVENT_PUBLISH_STALE_PENDING: &str = "review_publish_stale_pending";
/// Event: a stale-generation publication was suppressed.
pub const EVENT_SUPPRESSED_STALE_GENERATION: &str =
    "review_publication_suppressed_stale_generation";
/// Finalizer event: PR closed without merge at finalization time —
/// quiet skip + structured event (row C).
pub const EVENT_SKIPPED_PR_CLOSED_UNMERGED: &str = "review_skipped_pr_closed_unmerged";
/// Finalizer event: PR merged at finalization time under
/// cancel-on-merge — quiet skip + structured event (row D).
pub const EVENT_SKIPPED_PR_MERGED: &str = "review_skipped_pr_merged";

fn emit_publish_started(repo: &str, pr: u64, head_sha: &str) {
    info!(
        target: "caduceus",
        event = EVENT_PUBLISH_STARTED,
        repo = repo,
        pr = pr,
        head_sha = head_sha,
        "review publication started"
    );
}

fn emit_published(repo: &str, pr: u64, head_sha: &str) {
    info!(
        target: "caduceus",
        event = EVENT_PUBLISHED,
        repo = repo,
        pr = pr,
        head_sha = head_sha,
        "review published to the sticky PR comment"
    );
}

fn emit_publish_interrupted(repo: &str, pr: u64, head_sha: &str, attempt_count: u32) {
    warn!(
        target: "caduceus",
        event = EVENT_PUBLISH_INTERRUPTED,
        repo = repo,
        pr = pr,
        head_sha = head_sha,
        publication_attempt_count = attempt_count,
        "publication attempt interrupted before its outcome; \
         reconciled as failed-retryable"
    );
}

fn emit_publish_stale_pending(repo: &str, pr: u64, head_sha: &str, pending_age_seconds: i64) {
    warn!(
        target: "caduceus",
        event = EVENT_PUBLISH_STALE_PENDING,
        repo = repo,
        pr = pr,
        head_sha = head_sha,
        pending_age_seconds = pending_age_seconds,
        "passed verdict still unpublished past the stale threshold"
    );
}

fn emit_publish_failed_retryable(repo: &str, pr: u64, head_sha: &str) {
    info!(
        target: "caduceus",
        event = EVENT_PUBLISH_FAILED_RETRYABLE,
        repo = repo,
        pr = pr,
        head_sha = head_sha,
        "review publication failed; retry scheduled with backoff"
    );
}

fn emit_suppressed_stale_generation(repo: &str, pr: u64, head_sha: &str) {
    info!(
        target: "caduceus",
        event = EVENT_SUPPRESSED_STALE_GENERATION,
        repo = repo,
        pr = pr,
        head_sha = head_sha,
        "stale-generation publication suppressed; result remains in history"
    );
}

fn emit_skipped_pr_closed_unmerged(repo: &str, pr: u64, head_sha: &str) {
    info!(
        target: "caduceus",
        event = EVENT_SKIPPED_PR_CLOSED_UNMERGED,
        repo = repo,
        pr = pr,
        head_sha = head_sha,
        "publication skipped: PR closed without merge"
    );
}

fn emit_skipped_pr_merged(repo: &str, pr: u64, head_sha: &str, merge_commit_sha: Option<&str>) {
    info!(
        target: "caduceus",
        event = EVENT_SKIPPED_PR_MERGED,
        repo = repo,
        pr = pr,
        head_sha = head_sha,
        merge_commit_sha = merge_commit_sha.unwrap_or(""),
        "publication skipped: PR merged"
    );
}

// ---------------------------------------------------------------------------
// Terminal sentinels (Option 2 classification — see module docs)
// ---------------------------------------------------------------------------

/// `last_publish_error` sentinel: PR lookup 404 (row B).
pub const PUBLISH_ERROR_PR_NOT_FOUND: &str = "pr_not_found";
/// `last_publish_error` sentinel: PR closed without merge (row C).
pub const PUBLISH_ERROR_CLOSED_UNMERGED: &str = "closed_unmerged";
/// `last_publish_error` sentinel: PR merged under cancel-on-merge (row D).
pub const PUBLISH_ERROR_MERGED: &str = "merged";
/// `last_publish_error` sentinel: stale-generation suppression.
pub const PUBLISH_ERROR_SUPPRESSED_STALE: &str = "suppressed_stale_generation";
/// `last_publish_error` sentinel: the durable result carries no
/// publishable review (non-success execution result).
pub const PUBLISH_ERROR_NO_PUBLISHABLE_RESULT: &str = "no_publishable_result";
/// `last_publish_error` sentinel: the owning process exited after
/// the claim but before any terminal save.
pub const PUBLISH_ERROR_INTERRUPTED: &str = "interrupted_by_restart";

/// Pending-age threshold for the stale signal: above the 1h backoff
/// cap, so a backing-off row warns at most once per poll past the
/// longest legitimate wait instead of on every retry cycle.
pub const STALE_PENDING_THRESHOLD_SECS: i64 = 3600;

// ---------------------------------------------------------------------------
// Due-scan types
// ---------------------------------------------------------------------------

/// One `(repo, pr)` finalization the poll should run: the completing
/// run's identity and the generation to guard against.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DueFinalization {
    /// Repository the PR lives in.
    pub repository: RepositoryId,
    /// PR number.
    pub pull_request: u64,
    /// The completing run's `review_generation` — the value the guard
    /// compares against the current `ReviewState.review_generation`.
    pub run_generation: u64,
    /// Head SHA of the completing run (the history-row lookup key).
    pub head_sha: String,
}

/// One `(repo, pr)` check-lane entry the poll's scan should run:
/// a published row whose check lane is mid-flight (Queued/Running
/// with intent bound to the current generation and retry debt
/// elapsed), or a Validation-abandoned zombie needing upstream
/// supersede recovery.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DueCheckPublication {
    /// Repository the PR lives in.
    pub repository: RepositoryId,
    /// PR number.
    pub pull_request: u64,
    /// Bound check head SHA (history-row lookup key).
    pub head_sha: String,
    /// Current review generation the check binding belongs to.
    pub generation: u64,
    /// Bound upstream run id, when one exists.
    pub check_run_id: Option<u64>,
    /// True for Abandoned+Validation zombie-recovery entries.
    pub zombie_recovery: bool,
}

/// One unpublished `(repo, pr)` awaiting reconciliation: the state
/// row plus the durable completion it must publish (head SHA and
/// completion instant from the newest history row of the current
/// generation).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingPublication {
    /// Current state row (never `Published`).
    pub state: ReviewState,
    /// Head SHA of the durable result to publish.
    pub head_sha: String,
    /// When that result completed; pending age is measured from here.
    pub completed_at: DateTime<Utc>,
    /// Verdict parsed from the durable history result (`None` when
    /// the result carries no review or does not parse). The stale
    /// signal keys on this, not on the state projection, so a crash
    /// between the history append and the state save cannot hide
    /// (or fabricate) an aged passed verdict.
    pub verdict: Option<Verdict>,
}

/// What one reconciliation pass decided.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PublicationReconcileStats {
    /// `Publishing` strands moved to `FailedRetryable`.
    pub interrupted: u32,
    /// Aged passed verdicts that raised the stale signal.
    pub stale_pending_warned: u32,
}

/// What one [`finalize_review`] step decided.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FinalizeOutcome {
    /// No state row / no durable result for the run — nothing to
    /// finalize. Quiet: no event, no write.
    NoState,
    /// `publication_state` was already `Published` (final or
    /// finalized-without-publication). No write, no GitHub call.
    AlreadyFinal,
    /// `FailedRetryable` whose `next_publish_at` is still in the
    /// future. No write, no GitHub call.
    SkipRetryNotDue,
    /// The claim's CAS save lost to a newer admission
    /// (generation regression). No GitHub call.
    SkipConcurrent,
    /// Stale generation (pre-publish guard or post-publish CAS loss):
    /// history only, presentation untouched by this run.
    SuppressedStaleGeneration,
    /// Comment created/updated; `sticky_comment_id` persisted.
    Published,
    /// Byte-identical re-publication confirmed (`Unchanged`); no PATCH.
    PublishedUnchanged,
    /// Gone-state A recovery: comment adopted/recreated via marker
    /// search; new id persisted.
    PublishedRecreated,
    /// Gone-state B: PR 404 — quiet skip, never recreate (no event).
    PrGone,
    /// Gone-state C: closed-unmerged — quiet skip + event.
    SkippedClosedUnmerged,
    /// Gone-state D: merged under cancel-on-merge — quiet skip + event.
    SkippedMerged,
    /// Publication failed; retry scheduled with persisted backoff.
    FailedRetryable {
        /// When the next publication attempt may run.
        next_attempt_at: DateTime<Utc>,
    },
}

// Backoff (plan: min(2^min(n,12) * 30s, 1h))

/// Publication backoff for the n-th attempt: `min(2^min(n,12) * 30s,
/// 3600s)` — 60s, 2m, 4m, 8m, 16m, 32m, 1h cap. `n` is
/// `publication_attempt_count` (publication retries — never the worker
/// attempt counter).
pub fn backoff_delay(publication_attempt_count: u32) -> chrono::Duration {
    let shift = publication_attempt_count.min(12);
    let secs = (1u64 << shift) * 30;
    chrono::Duration::seconds((secs.min(3600)) as i64)
}

/// Char-boundary-safe truncation for `last_publish_error` (cap is the
/// validator's `MAX_PUBLISH_ERROR_BYTES`).
pub(crate) fn truncate_error(msg: &str) -> String {
    if msg.len() <= MAX_PUBLISH_ERROR_BYTES {
        return msg.to_string();
    }
    let mut end = MAX_PUBLISH_ERROR_BYTES;
    while end > 0 && !msg.is_char_boundary(end) {
        end -= 1;
    }
    msg[..end].to_string()
}

// ---------------------------------------------------------------------------
// Claim (Pending|FailedRetryable|Publishing → Publishing, CAS-guarded)
// ---------------------------------------------------------------------------

/// Persist the `Publishing` claim for `state`:
/// `publication_state := Publishing`, `publication_attempt_count += 1`,
/// retry debt cleared. The equal-generation write is allowed by
/// `save_review_state`; a generation-regression rejection (a newer
/// admission won the race) returns `Ok(false)` — the caller must not
/// publish. Any other store error propagates.
pub fn claim_for_publication(store: &ReviewStore, state: &ReviewState) -> CaduceusResult<bool> {
    let mut claimed = state.clone();
    claimed.publication_state = PublicationState::Publishing;
    claimed.publication_attempt_count = claimed.publication_attempt_count.saturating_add(1);
    claimed.next_publish_at = None;
    match store.save_review_state(&claimed) {
        Ok(()) => Ok(true),
        Err(CaduceusError::StateCorrupt { .. }) => Ok(false),
        Err(err) => Err(err),
    }
}

/// Reconcile strands left by an exited process before the due scan:
///
/// - A `Publishing` row is an attempt that started (claim persisted,
///   attempt consumed) but never reached a terminal save — the
///   process died mid-publish. It becomes `FailedRetryable` due
///   immediately (`next_publish_at = now`; the attempt already
///   consumed its count, so no new increment) and emits the
///   interrupted terminal outcome. Re-publication stays idempotent
///   via marker adoption, so a strand whose comment actually landed
///   before the exit never duplicates.
/// - A passed verdict still unpublished past
///   [`STALE_PENDING_THRESHOLD_SECS`] since its durable completion
///   raises the stale signal. Informational only: the row keeps its
///   state and the due scan still owns the retry.
///
/// Runs at the head of every publication poll, when no attempt of
/// this process can be in flight (claims happen inside the poll,
/// sequentially), so every `Publishing` row seen here is by
/// construction a strand. A generation-regression save loss means a
/// newer admission now owns the row; the strand is left to it.
pub fn reconcile_interrupted_publications(
    store: &ReviewStore,
    now: DateTime<Utc>,
) -> CaduceusResult<PublicationReconcileStats> {
    let mut stats = PublicationReconcileStats::default();
    for pending in store.pending_publications()? {
        let repo = pending.state.repository.full_name();
        let pr = pending.state.pull_request;
        let pending_age_seconds = (now - pending.completed_at).num_seconds();
        if pending.verdict == Some(Verdict::Pass)
            && pending_age_seconds > STALE_PENDING_THRESHOLD_SECS
        {
            emit_publish_stale_pending(&repo, pr, &pending.head_sha, pending_age_seconds);
            stats.stale_pending_warned = stats.stale_pending_warned.saturating_add(1);
        }
        if pending.state.publication_state != PublicationState::Publishing {
            continue;
        }
        let mut stranded = pending.state.clone();
        stranded.publication_state = PublicationState::FailedRetryable;
        stranded.next_publish_at = Some(now);
        stranded.last_publish_error = Some(PUBLISH_ERROR_INTERRUPTED.to_string());
        match store.save_review_state(&stranded) {
            Ok(()) => {
                emit_publish_interrupted(
                    &repo,
                    pr,
                    &pending.head_sha,
                    pending.state.publication_attempt_count,
                );
                stats.interrupted = stats.interrupted.saturating_add(1);
            }
            Err(err @ CaduceusError::StateCorrupt { .. }) => {
                warn!(
                    target: "caduceus",
                    error = %err,
                    repo = repo,
                    pr = pr,
                    head_sha = pending.head_sha,
                    "interrupted-publication reconcile lost the generation race; \
                     the newer admission owns the row"
                );
            }
            Err(err) => return Err(err),
        }
    }
    Ok(stats)
}

// ---------------------------------------------------------------------------
// The FSM step
// ---------------------------------------------------------------------------

/// Read `schema_version` from a persisted result document
/// without full validation (branch peek only; the typed parsers
/// validate afterwards).
pub(crate) fn peek_schema_version(result_json: &str) -> Option<u32> {
    let value: serde_json::Value = serde_json::from_str(result_json).ok()?;
    value
        .get("schema_version")?
        .as_u64()
        .and_then(|version| u32::try_from(version).ok())
}

/// Run one publication-finalization step for a due finalization (the
/// FSM core, plan). Guards run before any write; no GitHub call
/// happens before the claim succeeds.
pub async fn finalize_review(
    client: &Client,
    cfg: &Config,
    store: &ReviewStore,
    due: &DueFinalization,
    now: DateTime<Utc>,
    lane: &LaneContext,
) -> CaduceusResult<FinalizeOutcome> {
    let repo_full = due.repository.full_name();
    let owner = due.repository.owner.as_str();
    let repo_name = due.repository.repo.as_str();

    let Some(mut state) = store.review_state(&due.repository, due.pull_request)? else {
        return Ok(FinalizeOutcome::NoState);
    };

    // Generation guard (AC2). `run_generation >
    // review_generation` is impossible under the monotonic admission
    // CAS — treat as NoState (corrupt) rather than publishing.
    if due.run_generation > state.review_generation {
        return Ok(FinalizeOutcome::NoState);
    }
    if due.run_generation < state.review_generation {
        emit_suppressed_stale_generation(&repo_full, due.pull_request, &due.head_sha);
        return Ok(FinalizeOutcome::SuppressedStaleGeneration);
    }

    // Pre-state guards: no write, no GitHub call.
    match state.publication_state {
        PublicationState::Published => return Ok(FinalizeOutcome::AlreadyFinal),
        PublicationState::FailedRetryable
            if state.next_publish_at.map(|t| t > now).unwrap_or(false) =>
        {
            return Ok(FinalizeOutcome::SkipRetryNotDue);
        }
        _ => {}
    }

    // Durable-result-before-publication invariant: the canonical result
    // must already be in history. Nothing here re-runs the model.
    let rows = store.history_for_head_sha(&due.repository, due.pull_request, &due.head_sha)?;
    let Some(row) = rows.last() else {
        return Ok(FinalizeOutcome::NoState);
    };
    // Branch on the persisted schema version (peek only): v1/v2/v3
    // rows publish through the canonical v3 renderer (v1/v2 blobs
    // migrate in memory inside `parse_review_result_any`); there is
    // no v1->v2 downgrade writer, and the M12 suites pin the v1
    // *renderer* itself. The v1 `publish`/`render_sticky_comment`
    // path is retained for Phase-6/M12 with no production caller —
    // do not route due rows there; the canonical path is
    // `publish_v3` via `parse_review_result_any`.
    let publication_mode = cfg
        .auto_review()
        .map(|ar| ar.publication_mode)
        .unwrap_or(PublicationMode::Update);
    let (verdict, sticky_result, merge_commit_sha, lane_seed) = if matches!(
        peek_schema_version(&row.result_json),
        Some(REVIEW_SCHEMA_VERSION)
            | Some(REVIEW_SCHEMA_VERSION_V2)
            | Some(REVIEW_SCHEMA_VERSION_V3)
    ) {
        // Known-version malformed blobs ride the same recorded
        // refusal as the else arm (#515, Barkley gen-1 on #551):
        // claim + local mirror + `save_retryable`, never a
        // pre-claim `?` that spins identically every poll.
        let result_v3 = match parse_review_result_any(&row.result_json) {
            Ok(result_v3) => result_v3,
            Err(err) => {
                if !claim_for_publication(store, &state)? {
                    return Ok(FinalizeOutcome::SkipConcurrent);
                }
                state.publication_state = PublicationState::Publishing;
                state.publication_attempt_count = state.publication_attempt_count.saturating_add(1);
                state.next_publish_at = None;
                return save_retryable(store, &mut state, due, &err, now);
            }
        };
        let Some(review_v3) = &result_v3.review else {
            // Well-formed no-review row: record check intent in
            // the same terminal save, then run the lane with an
            // ExecutionError seed (sticky sentinel unchanged).
            if lane.gates_enabled() {
                apply_record_intent(&mut state, &due.head_sha, due.run_generation);
            }
            finalize_without_publication(
                store,
                &mut state,
                &row.head_sha,
                &row.review_run_id,
                PUBLISH_ERROR_NO_PUBLISHABLE_RESULT,
                now,
            )?;
            let seed = LaneSeed::execution_error(result_v3.meta.started_at);
            run_lane_pass_after_sticky(
                client,
                cfg,
                store,
                &due.repository,
                due.pull_request,
                &due.head_sha,
                due.run_generation,
                &seed,
                lane,
                now,
                false,
            )
            .await;
            return Ok(FinalizeOutcome::NoState);
        };
        let verdict = review_v3.verdict;
        // Check-lane intent rides the claim save below (gated on
        // flag+auth; fork posture is evaluated in the lane pass).
        if lane.gates_enabled() {
            apply_record_intent(&mut state, &due.head_sha, due.run_generation);
        }
        // Claim (CAS vehicle for the generation guard under races).
        if !claim_for_publication(store, &state)? {
            return Ok(FinalizeOutcome::SkipConcurrent);
        }
        state.publication_state = PublicationState::Publishing;
        state.publication_attempt_count = state.publication_attempt_count.saturating_add(1);
        state.next_publish_at = None;
        emit_publish_started(&repo_full, due.pull_request, &due.head_sha);
        let pr_state = match poll_pr_merge_status(client, owner, repo_name, due.pull_request).await
        {
            Ok(pr_state) => pr_state,
            Err(err) => {
                return save_retryable(store, &mut state, due, &err, now);
            }
        };
        let arm_merge_sha = match &pr_state {
            MergeStatus::Merged { merge_commit_sha } => Some(merge_commit_sha.clone()),
            _ => None,
        };
        // Provenance suffix (info only): a run that executed via
        // the OCI binary layer stamps `-oci` onto the engine
        // identifier in the published comment. Render-only — the
        // stored row and the capture keep the bare engine version,
        // so history and echo checks stay byte-identical. Scoped
        // to native v3 rows: migrated v1/v2 labels keep their
        // honest historical provenance.
        let mut meta = result_v3.meta.clone();
        if meta.engine_version == crate::review::engine::synth::ENGINE_VERSION
            && crate::executor::oci_tail::review_executed_via_oci(cfg)
            && meta.engine_version.len() + "-oci".len() <= crate::review::MAX_ENGINE_VERSION_BYTES
        {
            meta.engine_version.push_str("-oci");
        }
        let input_v3 = RenderInputV3 {
            review: review_v3,
            meta: Some(&meta),
            reviewed_head_sha: &due.head_sha,
            current_head_sha: None,
            review_generation: due.run_generation,
            publication_mode,
            repo_full_name: Some(&repo_full),
            show_spend: crate::infra::config::show_spend(cfg),
            min_display_confidence: cfg.auto_review().and_then(|ar| ar.min_display_confidence),
        };
        let sticky = publish_v3(
            client,
            cfg,
            owner,
            repo_name,
            due.pull_request,
            &state,
            &input_v3,
            pr_state,
        )
        .await;
        let (outcome, has_fail) =
            derive_check_outcome(result_v3.status, Some(review_v3), &result_v3.meta);
        let lane_seed = LaneSeed {
            derived: Some((outcome, has_fail)),
            started_at: result_v3.meta.started_at,
            finding_lines: render_finding_lines_v3(review_v3),
            spend_footer: seed_spend_footer(&meta, input_v3.show_spend),
        };
        (verdict, sticky, arm_merge_sha, lane_seed)
    } else {
        // Unknown-version / corrupt rows (#515 option A): the peek
        // is outside {1,2,3} (or absent), so the v1 parse refuses.
        // Record the refusal on the retryable path instead of
        // propagating pre-claim: claim first (attempt advances,
        // backoff grows), mirror the claim into the local state
        // (`claim_for_publication` mutates only its internal
        // clone; `save_retryable` persists the caller's state),
        // then `save_retryable`. No GitHub call is made; the entry
        // guard skips later polls until the backoff instant, and
        // a binary that later knows the version publishes the
        // row normally (self-heal).
        let result = match parse_review_result(&row.result_json) {
            Ok(result) => result,
            Err(err) => {
                if !claim_for_publication(store, &state)? {
                    return Ok(FinalizeOutcome::SkipConcurrent);
                }
                state.publication_state = PublicationState::Publishing;
                state.publication_attempt_count = state.publication_attempt_count.saturating_add(1);
                state.next_publish_at = None;
                return save_retryable(store, &mut state, due, &err, now);
            }
        };
        let Some(review) = &result.review else {
            if lane.gates_enabled() {
                apply_record_intent(&mut state, &due.head_sha, due.run_generation);
            }
            finalize_without_publication(
                store,
                &mut state,
                &row.head_sha,
                &row.review_run_id,
                PUBLISH_ERROR_NO_PUBLISHABLE_RESULT,
                now,
            )?;
            let seed = LaneSeed::execution_error(None);
            run_lane_pass_after_sticky(
                client,
                cfg,
                store,
                &due.repository,
                due.pull_request,
                &due.head_sha,
                due.run_generation,
                &seed,
                lane,
                now,
                false,
            )
            .await;
            return Ok(FinalizeOutcome::NoState);
        };
        let verdict = review.verdict;
        if lane.gates_enabled() {
            apply_record_intent(&mut state, &due.head_sha, due.run_generation);
        }
        // Claim (CAS vehicle for the generation guard under races).
        if !claim_for_publication(store, &state)? {
            return Ok(FinalizeOutcome::SkipConcurrent);
        }
        state.publication_state = PublicationState::Publishing;
        state.publication_attempt_count = state.publication_attempt_count.saturating_add(1);
        state.next_publish_at = None;
        emit_publish_started(&repo_full, due.pull_request, &due.head_sha);
        let pr_state = match poll_pr_merge_status(client, owner, repo_name, due.pull_request).await
        {
            Ok(pr_state) => pr_state,
            Err(err) => {
                return save_retryable(store, &mut state, due, &err, now);
            }
        };
        let arm_merge_sha = match &pr_state {
            MergeStatus::Merged { merge_commit_sha } => Some(merge_commit_sha.clone()),
            _ => None,
        };
        let input = RenderInput {
            review,
            reviewed_head_sha: &due.head_sha,
            current_head_sha: None,
            review_generation: due.run_generation,
            publication_mode,
        };
        let sticky = publish(
            client,
            cfg,
            owner,
            repo_name,
            due.pull_request,
            &state,
            &input,
            pr_state,
        )
        .await;
        let (outcome, has_fail) = derive_check_outcome_v1(review);
        let lane_seed = LaneSeed {
            derived: Some((outcome, has_fail)),
            started_at: None,
            finding_lines: render_finding_lines_v1(review),
            spend_footer: None,
        };
        (verdict, sticky, arm_merge_sha, lane_seed)
    };
    let sticky = match sticky_result {
        Ok(sticky) => sticky,
        Err(err) => {
            return save_retryable(store, &mut state, due, &err, now);
        }
    };

    // Sticky terminal saves run first (byte-unchanged); the check
    // lane pass follows and can never alter this outcome (R-ISO-1).
    // Gone-state arms override the seed disposition to external
    // invalidation; the defensive suppression arm skips the lane.
    let mut lane_external = false;
    let mut lane_skip = false;
    let outcome = match sticky {
        StickyOutcome::Published { comment_id } => {
            finalize_published(
                store,
                &mut state,
                verdict,
                &row.head_sha,
                &row.review_run_id,
                comment_id,
                now,
            )?;
            emit_published(&repo_full, due.pull_request, &due.head_sha);
            FinalizeOutcome::Published
        }
        StickyOutcome::Unchanged { comment_id } => {
            finalize_published(
                store,
                &mut state,
                verdict,
                &row.head_sha,
                &row.review_run_id,
                comment_id,
                now,
            )?;
            emit_published(&repo_full, due.pull_request, &due.head_sha);
            FinalizeOutcome::PublishedUnchanged
        }
        StickyOutcome::CommentGoneRecreated { new_comment_id } => {
            finalize_published(
                store,
                &mut state,
                verdict,
                &row.head_sha,
                &row.review_run_id,
                new_comment_id,
                now,
            )?;
            emit_published(&repo_full, due.pull_request, &due.head_sha);
            FinalizeOutcome::PublishedRecreated
        }
        StickyOutcome::PrNotFound => {
            lane_external = true;
            // Gone-state B: quiet skip, no event, never recreate.
            finalize_without_publication(
                store,
                &mut state,
                &row.head_sha,
                &row.review_run_id,
                PUBLISH_ERROR_PR_NOT_FOUND,
                now,
            )?;
            FinalizeOutcome::PrGone
        }
        StickyOutcome::PrClosedUnmerged => {
            lane_external = true;
            // Gone-state C: quiet skip + event; history remains.
            emit_skipped_pr_closed_unmerged(&repo_full, due.pull_request, &due.head_sha);
            finalize_without_publication(
                store,
                &mut state,
                &row.head_sha,
                &row.review_run_id,
                PUBLISH_ERROR_CLOSED_UNMERGED,
                now,
            )?;
            FinalizeOutcome::SkippedClosedUnmerged
        }
        StickyOutcome::PrMerged => {
            lane_external = true;
            // Gone-state D: quiet skip + event; history and any
            // prior sticky comment remain; verdict is recorded.
            emit_skipped_pr_merged(
                &repo_full,
                due.pull_request,
                &due.head_sha,
                merge_commit_sha.as_deref(),
            );
            finalize_merged(
                store,
                &mut state,
                verdict,
                &row.head_sha,
                &row.review_run_id,
                now,
            )?;
            FinalizeOutcome::SkippedMerged
        }
        StickyOutcome::PrMergedSuppressed | StickyOutcome::SuppressedStaleGeneration => {
            lane_skip = true;
            // Defensive mapping (publish itself never returns these —
            // see sticky_comment.rs); treated as the suppression.
            emit_suppressed_stale_generation(&repo_full, due.pull_request, &due.head_sha);
            finalize_without_publication(
                store,
                &mut state,
                &row.head_sha,
                &row.review_run_id,
                PUBLISH_ERROR_SUPPRESSED_STALE,
                now,
            )?;
            FinalizeOutcome::SuppressedStaleGeneration
        }
    };
    if !lane_skip {
        run_lane_pass_after_sticky(
            client,
            cfg,
            store,
            &due.repository,
            due.pull_request,
            &due.head_sha,
            due.run_generation,
            &lane_seed,
            lane,
            now,
            lane_external,
        )
        .await;
    }
    Ok(outcome)
}

/// Terminal save for a published comment: `Published` + sticky id,
/// retry debt cleared, review observations recorded, event emitted by
/// the caller. A CAS regression on the save (a newer admission reset
/// the row mid-publish) leaves the state to the newer generation and
/// reports the suppression — the GitHub call already happened;
/// byte-identical idempotency keeps any later re-publish duplicate-free.
fn finalize_published(
    store: &ReviewStore,
    state: &mut ReviewState,
    verdict: Verdict,
    head_sha: &str,
    run_id: &str,
    comment_id: u64,
    now: DateTime<Utc>,
) -> CaduceusResult<()> {
    state.publication_state = PublicationState::Published;
    state.sticky_comment_id = Some(comment_id);
    state.next_publish_at = None;
    state.last_publish_error = None;
    state.last_reviewed_head_sha = Some(head_sha.to_string());
    state.last_verdict = Some(verdict);
    state.last_published_verdict = Some(verdict);
    state.last_reviewed_at = Some(now);
    state.last_run_id = Some(run_id.to_string());
    match store.save_review_state(state) {
        Ok(()) => Ok(()),
        Err(err @ CaduceusError::StateCorrupt { .. }) => {
            tracing::warn!(
                error = %err,
                repo = state.repository.full_name(),
                pr = state.pull_request,
                "terminal publication save lost the generation race; \
                 the newer admission owns the presentation"
            );
            // The comment WAS published; report the race without
            // failing the step.
            Ok(())
        }
        Err(err) => Err(err),
    }
}

/// Terminal save for a merged-PR quiet skip: like
/// [`finalize_without_publication`] but also records `last_verdict`
/// so a newer generation's outcome is not shadowed by an older one.
fn finalize_merged(
    store: &ReviewStore,
    state: &mut ReviewState,
    verdict: Verdict,
    head_sha: &str,
    run_id: &str,
    now: DateTime<Utc>,
) -> CaduceusResult<()> {
    state.publication_state = PublicationState::Published;
    state.next_publish_at = None;
    state.last_publish_error = Some(PUBLISH_ERROR_MERGED.to_string());
    state.last_reviewed_head_sha = Some(head_sha.to_string());
    state.last_verdict = Some(verdict);
    state.last_reviewed_at = Some(now);
    state.last_run_id = Some(run_id.to_string());
    match store.save_review_state(state) {
        Ok(()) => Ok(()),
        Err(err @ CaduceusError::StateCorrupt { .. }) => {
            tracing::warn!(
                error = %err,
                repo = state.repository.full_name(),
                pr = state.pull_request,
                "merged-skip finalization save lost the generation race; \
                 the newer admission owns the state"
            );
            Ok(())
        }
        Err(err) => Err(err),
    }
}

/// Terminal save for a finalization that completes WITHOUT publishing
/// (Option 2 sentinel — see module docs): `Published` state marker +
/// the reason in `last_publish_error`. Review observations are still
/// recorded: the review completed; only its presentation is absent.
fn finalize_without_publication(
    store: &ReviewStore,
    state: &mut ReviewState,
    head_sha: &str,
    run_id: &str,
    sentinel: &str,
    now: DateTime<Utc>,
) -> CaduceusResult<()> {
    state.publication_state = PublicationState::Published;
    state.next_publish_at = None;
    state.last_publish_error = Some(sentinel.to_string());
    state.last_reviewed_head_sha = Some(head_sha.to_string());
    state.last_reviewed_at = Some(now);
    state.last_run_id = Some(run_id.to_string());
    match store.save_review_state(state) {
        Ok(()) => Ok(()),
        Err(err @ CaduceusError::StateCorrupt { .. }) => {
            tracing::warn!(
                error = %err,
                repo = state.repository.full_name(),
                pr = state.pull_request,
                "finalization save lost the generation race; \
                 the newer admission owns the state"
            );
            Ok(())
        }
        Err(err) => Err(err),
    }
}

/// Retryable-failure save (AC1, AC4): `FailedRetryable` + persisted
/// exponential backoff + truncated error. The model is never re-run.
fn save_retryable(
    store: &ReviewStore,
    state: &mut ReviewState,
    due: &DueFinalization,
    err: &CaduceusError,
    now: DateTime<Utc>,
) -> CaduceusResult<FinalizeOutcome> {
    let next_attempt_at = now + backoff_delay(state.publication_attempt_count);
    state.publication_state = PublicationState::FailedRetryable;
    state.next_publish_at = Some(next_attempt_at);
    state.last_publish_error = Some(truncate_error(&err.to_string()));
    match store.save_review_state(state) {
        Ok(()) => {}
        Err(err @ CaduceusError::StateCorrupt { .. }) => {
            tracing::warn!(
                error = %err,
                repo = due.repository.full_name(),
                pr = due.pull_request,
                "retry save lost the generation race; the newer \
                 admission owns the publication state"
            );
            return Ok(FinalizeOutcome::SkipConcurrent);
        }
        Err(err) => return Err(err),
    }
    emit_publish_failed_retryable(&due.repository.full_name(), due.pull_request, &due.head_sha);
    Ok(FinalizeOutcome::FailedRetryable { next_attempt_at })
}
