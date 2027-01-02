//! Claim-side review dispatch.
//!
//! [`run_review_claim`] is the review-claim drain entry point:
//! the step-6 drain loop
//! (`src/daemon/tick/mod.rs`) claims review entries via
//! `ReviewStore::acquire_next_review` and spawns this function. It
//! operates on a [`ClaimedReview`] + [`ReviewRunGuard`] — never on
//! an issue-shaped guard (review identity never
//! enters `IssueKey`; claim files never mix).
//!
//! Routing contract:
//!
//! | Condition | Error | Route |
//! | Worker exit / missing result / `status:failure` / validation reject | `Worker` / `ReviewSchemaVersion` | retry (budget burns) |
//! | Mutation violation post-run | `ReviewSourceMutation` | Terminal (NeedsAttention, worktree KEPT) |
//! | Head SHA gone at mirror fetch | `HeadShaUnavailable` | fourth route → `finish_skip` |
//! | PR fetch 404 / closed-unmerged / merged | `ReviewGone` | fourth route → `finish_skip` |
//! | Oversized diff | none (not an error) | direct `finish_skip` |
//! | Valid result | none | history append + `complete_review` |
//! | Infra (transport, git, IO, OCI) | `Infrastructure` | `finish_infrastructure` |
//!
//! Result path: the daemon reads the worker result
//! EXCLUSIVELY from `ExecutorOutcome.result_path`
//! (`<state_dir>/oci-runs/<run_id>/output/worker-result.json`).
//! No legacy fallback, no synthesized result: a missing result
//! file is an execution failure through the retry budget.

use std::path::PathBuf;
use std::sync::Arc;

use chrono::Utc;
use tokio_util::sync::CancellationToken;
use tracing::info;

use crate::daemon::orchestration::{classify_error, FailureClass, ReviewRunGuard, Services};
use crate::github::pr::fetch_pull_request;
use crate::github::{Client, RateLimitInfo};
use crate::infra::config::{BudgetPreset, Config, ExpertLimits};
use crate::infra::error::{CaduceusError, CaduceusResult};
use crate::repo::fork_quarantine::ForkQuarantine;
use crate::repo::review_worktree::review_worktree_path_from_root;
use crate::repo::{capture_control_file_digests, BareMirror, ReviewWorktree};
use crate::review::{ExecutionStatus, ReviewTarget, Verdict};
use crate::state::meta::{MetaStore, RateLimitObservation, RateLimitObserver, TickOutcome};
use crate::state::review::{ClaimedReview, ReviewHistoryRow, ReviewPhase, ReviewStore};
use crate::worker::prompt::write_prompt;
use crate::worker::review_prompt::{
    build_review_prompt, emit_oversized_pr_skip, ReviewPromptInput, ReviewPromptOutcome,
    MAX_REVIEW_DIFF_BYTES,
};

use super::awaiting_review::{outcome_for_class, quiet_skip_kind, QuietSkipKind};

/// Git remote URL resolver for one review claim — the tick passes
/// `git_https_remote(&cfg.api_base, ..)`; tests inject a `file://`
/// resolver (mirror of `poll_review_step`'s seam). Owned so it can
/// ride into the spawned drain task ('static).
pub type RemoteResolver = Arc<dyn Fn(&str, &str) -> CaduceusResult<String> + Send + Sync>;

// Dispatch events (owners:)

/// Dispatch event: the review run was dispatched to the
/// executor.
pub const REVIEW_STARTED_EVENT: &str = "review_started";
/// Dispatch event: the worker completed a valid result.
pub const REVIEW_WORKER_COMPLETED_EVENT: &str = "review_worker_completed";
/// Dispatch event: execution failed (worker-attributable).
pub const REVIEW_EXECUTION_FAILED_EVENT: &str = "review_execution_failed";
/// Dispatch event: a retry was scheduled (attempts < budget).
pub const REVIEW_RETRY_SCHEDULED_EVENT: &str = "review_retry_scheduled";
/// Dispatch event: the review passed (verdict Pass).
pub const REVIEW_PASSED_EVENT: &str = "review_passed";
/// Dispatch event: the review failed (verdict Fail) —
/// deliberately distinct from `review_execution_failed`.
pub const REVIEW_FAILED_VERDICT_EVENT: &str = "review_failed_verdict";
/// Dispatch event: head SHA unavailable → quiet skip.
pub const REVIEW_SKIPPED_HEAD_SHA_UNAVAILABLE_EVENT: &str = "review_skipped_head_sha_unavailable";
/// Builder-chosen event (does not name it): PR 404 /
/// closed-unmerged / merged between admission and claim → quiet
/// skip. The `reason` field is `pr_not_found` | `closed_unmerged` |
/// `merged`.
pub const REVIEW_SKIPPED_PR_GONE_EVENT: &str = "review_skipped_pr_gone";
/// In-flight kill: the merge watcher cancelled the run because the
/// PR merged mid-worker. Distinct from `review_skipped_pr_gone`
/// (pre-dispatch) and from operator/timeout `finish_cancelled`.
pub const REVIEW_CANCELLED_PR_MERGED_EVENT: &str = "review_cancelled_pr_merged";

/// Effective OCI worker LLM key: dedicated worker env if non-empty,
/// otherwise the host key the sandbox copies into the worker slot.
fn effective_worker_llm_secret(cfg: &Config) -> Option<String> {
    let worker = std::env::var(crate::executor::sandbox_spec::WORKER_LLM_API_KEY_ENV)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty());
    worker.or_else(|| cfg.llm.api_key.clone())
}

fn emit_started(target: &ReviewTarget, run_id: &str) {
    info!(
        target: "caduceus",
        event = REVIEW_STARTED_EVENT,
        repo = target.repository.full_name(),
        pr = target.pull_request,
        head_sha = target.head_sha,
        run_id = run_id,
        "review run dispatched"
    );
}

fn emit_worker_completed(target: &ReviewTarget, run_id: &str) {
    info!(
        target: "caduceus",
        event = REVIEW_WORKER_COMPLETED_EVENT,
        repo = target.repository.full_name(),
        pr = target.pull_request,
        head_sha = target.head_sha,
        run_id = run_id,
        "review worker completed a valid result"
    );
}

fn emit_execution_failed(target: &ReviewTarget, run_id: &str, cause: &str) {
    info!(
        target: "caduceus",
        event = REVIEW_EXECUTION_FAILED_EVENT,
        repo = target.repository.full_name(),
        pr = target.pull_request,
        head_sha = target.head_sha,
        run_id = run_id,
        error = %cause,
        "review execution failed; routing through the retry budget"
    );
}

fn emit_retry_scheduled(target: &ReviewTarget, run_id: &str) {
    info!(
        target: "caduceus",
        event = REVIEW_RETRY_SCHEDULED_EVENT,
        repo = target.repository.full_name(),
        pr = target.pull_request,
        head_sha = target.head_sha,
        run_id = run_id,
        "review retry scheduled with backoff"
    );
}

fn emit_passed(target: &ReviewTarget, run_id: &str) {
    info!(
        target: "caduceus",
        event = REVIEW_PASSED_EVENT,
        repo = target.repository.full_name(),
        pr = target.pull_request,
        head_sha = target.head_sha,
        run_id = run_id,
        "review passed"
    );
}

fn emit_failed_verdict(target: &ReviewTarget, run_id: &str) {
    info!(
        target: "caduceus",
        event = REVIEW_FAILED_VERDICT_EVENT,
        repo = target.repository.full_name(),
        pr = target.pull_request,
        head_sha = target.head_sha,
        run_id = run_id,
        "review failed the code (verdict fail)"
    );
}

fn emit_skipped_head_sha_unavailable(target: &ReviewTarget, run_id: &str) {
    info!(
        target: "caduceus",
        event = REVIEW_SKIPPED_HEAD_SHA_UNAVAILABLE_EVENT,
        repo = target.repository.full_name(),
        pr = target.pull_request,
        head_sha = target.head_sha,
        run_id = run_id,
        "review skipped: head SHA unavailable (force-push + GC); \
         the successor SHA is admitted by the next poll"
    );
}

fn emit_skipped_pr_gone(target: &ReviewTarget, run_id: &str, reason: &str) {
    info!(
        target: "caduceus",
        event = REVIEW_SKIPPED_PR_GONE_EVENT,
        repo = target.repository.full_name(),
        pr = target.pull_request,
        head_sha = target.head_sha,
        run_id = run_id,
        reason = reason,
        "review skipped: PR gone (404, closed-unmerged, or merged)"
    );
}

fn emit_cancelled_pr_merged(target: &ReviewTarget, run_id: &str, merge_commit_sha: Option<&str>) {
    info!(
        target: "caduceus",
        event = REVIEW_CANCELLED_PR_MERGED_EVENT,
        repo = target.repository.full_name(),
        pr = target.pull_request,
        head_sha = target.head_sha,
        run_id = run_id,
        merge_commit_sha = merge_commit_sha.unwrap_or(""),
        "review cancelled in-flight: PR merged"
    );
}

// Review-side router (the routing table, review guard)

/// The review infra/retry router. Same
/// four-route fan-out, operating on a [`ReviewRunGuard`]:
///
/// 1. fourth route — `HeadShaUnavailable` / `ReviewGone` → quiet
///    `finish_skip` with the structured event (NOT NeedsAttention,
///    NOT retry-budget-consuming);
/// 2. terminal — mutation violation → `finish_mutation_violation`
///    (worktree KEPT); unknown terminal → `finish_needs_attention`;
/// 3. retry-budget — `finish_retry` (+ `review_execution_failed` /
///    `review_retry_scheduled`);
/// 4. infrastructure — `finish_infrastructure` (unchanged).
pub(crate) async fn handle_review_infra_or_retry(
    cfg: Config,
    guard: &mut ReviewRunGuard,
    err: &CaduceusError,
    class: crate::daemon::orchestration::FailureClass,
) -> CaduceusResult<TickOutcome> {
    // Capture the run id BEFORE any `finish_*` call consumes the
    // claim: every emit below fires around a transition that moves
    // the claim out of the guard (`run_id()` panics after `take`).
    let run_id = guard.run_id().to_string();

    // Fourth route: quiet skip BEFORE the three-route
    // fan-out. The variant match is shared with the issue
    // router (`quiet_skip_kind`) so the skip conditions live in ONE
    // place.
    if let Some(kind) = quiet_skip_kind(err) {
        match kind {
            QuietSkipKind::HeadShaUnavailable => {
                emit_skipped_head_sha_unavailable(guard.target(), &run_id);
            }
            QuietSkipKind::PrGone { reason } => {
                emit_skipped_pr_gone(guard.target(), &run_id, &reason);
            }
        }
        guard.finish_skip(&err.to_string()).await?;
        return Ok(TickOutcome::Processed);
    }
    if class.is_terminal() {
        let error_text = err.to_string();
        if matches!(err, CaduceusError::ReviewSourceMutation { .. }) {
            // Emits `review_mutation_violation` + routes to
            // NeedsAttention; the worktree is kept as forensic
            // evidence. Attempts NOT incremented.
            guard.finish_mutation_violation(err).await?;
        } else {
            guard
                .finish_needs_attention(
                    &error_text,
                    "terminal/unknown",
                    crate::daemon::tick::TERMINAL_UNKNOWN_RECOVERY_HINT,
                )
                .await?;
        }
        return Ok(TickOutcome::Failed);
    }
    if class.counts_against_retry_budget() {
        let error_text = err.to_string();
        emit_execution_failed(guard.target(), &run_id, &error_text);
        let new_phase = guard
            .finish_retry(&error_text, cfg.max_attempts_per_review)
            .await?;
        if new_phase == ReviewPhase::Queued {
            emit_retry_scheduled(guard.target(), &run_id);
        }
        return Ok(map_review_phase_to_outcome(new_phase));
    }
    let now = Utc::now();
    if let CaduceusError::RateLimited {
        reset_at,
        remaining,
        limit,
    } = err.source_error()
    {
        // `reset_at` is seconds-until-reset, never an epoch stamp.
        let wait_secs = (*reset_at).max(cfg.retry_backoff_seconds);
        observe_worker_rate_limit(&cfg, guard.state_dir(), *reset_at, *remaining, *limit);
        let not_before = now + chrono::Duration::seconds(wait_secs as i64);
        guard
            .finish_infrastructure(&err.to_string(), not_before)
            .await?;
        return Ok(TickOutcome::RateLimited);
    }
    let not_before = now + chrono::Duration::seconds(cfg.retry_backoff_seconds as i64);
    guard
        .finish_infrastructure(&err.to_string(), not_before)
        .await?;
    Ok(outcome_for_class(class))
}

fn observe_worker_rate_limit(
    cfg: &Config,
    state_dir: &std::path::Path,
    reset_at: u64,
    remaining: u32,
    limit: Option<u32>,
) {
    let opened = if cfg.state_backend == "sqlite" {
        MetaStore::open_sqlite(state_dir)
    } else {
        MetaStore::open(state_dir)
    };
    let meta = match opened {
        Ok(meta) => meta,
        Err(err) => {
            tracing::warn!(
                error = %err,
                "worker rate-limit observation skipped; metadata store failed to open"
            );
            return;
        }
    };
    let now = Utc::now();
    let obs = RateLimitObservation {
        limit,
        remaining,
        reset_at: RateLimitInfo {
            limit,
            remaining,
            reset_at_unix: now.timestamp().saturating_add(reset_at as i64),
            observed_at: now,
        }
        .reset_at(now),
        observed_at: now,
    };
    if let Err(err) = RateLimitObserver::new(&meta).observe(obs) {
        tracing::warn!(
            error = %err,
            "worker rate-limit observation failed to persist"
        );
    }
}

/// Map a review queue phase to the tick outcome the drain folds into
/// the outer tick state (mirror of the issue `map_phase_to_outcome`).
fn map_review_phase_to_outcome(phase: ReviewPhase) -> TickOutcome {
    match phase {
        ReviewPhase::Queued
        | ReviewPhase::InProgress
        | ReviewPhase::Done
        | ReviewPhase::Skipped => TickOutcome::Processed,
        ReviewPhase::Failed | ReviewPhase::NeedsAttention => TickOutcome::Failed,
    }
}

// Restate a missing-result read failure with its cause when the
// supervisor outcome proves the worker died without writing one.
// Returns `err` untouched unless the run ended abnormally, the
// error is a result-read rejection, and the result path is
// genuinely absent. `symlink_metadata` (not `Path::exists()`)
// keeps a dangling symlink on the `O_NOFOLLOW` rejection path
// instead of misreporting it as a missing file.
fn enrich_missing_result_error(
    err: CaduceusError,
    outcome: &crate::executor::SupervisorOutcome,
    result_path: &std::path::Path,
    state_dir: &std::path::Path,
    run_id: &str,
) -> CaduceusError {
    if outcome.status == 0 && !outcome.signaled {
        return err;
    }
    if !matches!(
        &err,
        CaduceusError::Worker {
            context: "read",
            ..
        }
    ) {
        return err;
    }
    if !matches!(
        std::fs::symlink_metadata(result_path),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound
    ) {
        return err;
    }
    let exit_desc = if outcome.signaled {
        format!("exited abnormally (status {}, signaled)", outcome.status)
    } else {
        format!("exited with status {}", outcome.status)
    };
    let engine_log = state_dir.join("oci-runs").join(run_id).join("engine.log");
    let log_suffix = if std::fs::symlink_metadata(&engine_log).is_ok_and(|m| m.is_file()) {
        format!("; see engine log at {}", engine_log.display())
    } else {
        String::new()
    };
    CaduceusError::Worker {
        context: "read",
        stderr: format!(
            "worker {exit_desc} without writing {}{log_suffix}",
            result_path.display()
        ),
    }
}

/// Run one review claim end-to-end. The drain
/// loop has already claimed `claimed` (the entry is `InProgress` and
/// the claim file exists); every fallible step classifies and routes
/// through [`handle_review_infra_or_retry`] so the entry always
/// reaches a terminal transition or a backoff requeue.
///
/// `resolve_remote` derives the git remote URL for a repo — the tick
/// passes `git_https_remote(&cfg.api_base,..)`; tests inject a
/// `file://` resolver (mirror of `poll_review_step`'s seam).
#[allow(clippy::too_many_arguments)]
pub(crate) async fn run_review_claim(
    cfg: Config,
    services: &Services,
    client: Arc<Client>,
    review_store: &ReviewStore,
    claimed: ClaimedReview,
    guard: &mut ReviewRunGuard,
    cancellation: CancellationToken,
    _http_status: &mut Option<u16>,
    _admit: crate::scheduler::Admission,
    resolve_remote: RemoteResolver,
    llm_binding: Option<crate::daemon::tick::llm_circuit::LlmProbeBinding>,
) -> CaduceusResult<TickOutcome> {
    let target = claimed.entry.target.clone();
    let run_id = guard.run_id().to_string();
    let runner = services.git.clone();

    // 1. Fetch the PR wire row. 404 maps to `Ok(None)` in the
    //    transport (auto-review gone-state B) → gone skip;
    //    closed-unmerged → gone skip; merged (when cancel_on_merge)
    //    → gone skip; every other error classifies and routes
    //    normally.
    let pr = match fetch_pull_request(
        client.as_ref(),
        &target.repository.owner,
        &target.repository.repo,
        target.pull_request,
    )
    .await
    {
        Ok(Some(pr)) => pr,
        Ok(None) => {
            let err = CaduceusError::ReviewGone {
                reason: "pr_not_found".to_string(),
            };
            let class = classify_error(&err);
            return handle_review_infra_or_retry(cfg, guard, &err, class).await;
        }
        Err(err) => {
            let class = classify_error(&err);
            return handle_review_infra_or_retry(cfg, guard, &err, class).await;
        }
    };
    if pr.state.as_deref() == Some("closed") && pr.merged != Some(true) {
        let err = CaduceusError::ReviewGone {
            reason: "closed_unmerged".to_string(),
        };
        let class = classify_error(&err);
        return handle_review_infra_or_retry(cfg, guard, &err, class).await;
    }
    if crate::infra::config::cancel_on_merge(&cfg) && pr.merged == Some(true) {
        let err = CaduceusError::ReviewGone {
            reason: "merged".to_string(),
        };
        let class = classify_error(&err);
        return handle_review_infra_or_retry(cfg, guard, &err, class).await;
    }

    // `review.engine: in_process` runs the
    // static engine in-tick over the bare mirror (no worktree,
    // no worker). PR fetch/gone routing above is shared; the
    // `oci` path below is byte-identical to the shipped flow.
    if cfg.review().map(|ar| ar.engine) == Some(crate::infra::config::ReviewEngine::InProcess) {
        return run_review_claim_in_process(
            cfg,
            services,
            client,
            review_store,
            claimed,
            guard,
            cancellation,
            &pr,
            resolve_remote,
            llm_binding,
        )
        .await;
    }

    // First-class binary OCI arm: `engine: oci` with the
    // binary-worker stanza runs the `caduceus worker-run` image
    // over the read-only bare mirror — no worktree, no harness
    // prompt file. The host tail (prep serialization, envelope
    // intake, capture persist) lives in `executor::oci_tail`.
    if crate::executor::oci_tail::review_executed_via_oci(&cfg) {
        return run_review_claim_oci_binary(
            cfg,
            services,
            client,
            review_store,
            claimed,
            guard,
            cancellation,
            &pr,
            resolve_remote,
            llm_binding,
        )
        .await;
    }

    // 2. Resolve the mirror that materialises the review worktree.
    //    A fork run routes through the per-PR
    //    quarantine clone: `ForkQuarantine::find_for_target` locates
    //    the clone under `<state_dir>/fork-quarantine/` created at
    //    admission; the worktree is created against it at the
    //    canonical `<repo_storage_root>/worktrees/review/...` path,
    //    and the quarantine is attached to the guard so every
    //    terminal route removes it. Non-fork runs keep the
    //    single-origin mirror path (byte-for-byte).
    let quarantine = ForkQuarantine::find_for_target(guard.state_dir(), &target);

    let worktree = if let Some(quarantine) = &quarantine {
        // The quarantine clone is the mirror: `git worktree add`
        // against it materialises the fork head into the canonical
        // review worktree location.
        let mirror = quarantine.as_bare_mirror();
        let worktree_path = review_worktree_path_from_root(
            &cfg.repo_storage_root,
            &target.repository.owner,
            &target.repository.repo,
            &run_id,
        );
        match ReviewWorktree::create_review_at_path(
            &runner,
            &mirror,
            worktree_path,
            &run_id,
            &target,
        )
        .await
        {
            Ok(wt) => wt,
            Err(err) => {
                let class = classify_error(&err);
                return handle_review_infra_or_retry(cfg, guard, &err, class).await;
            }
        }
    } else {
        let remote = match resolve_remote(&target.repository.owner, &target.repository.repo) {
            Ok(remote) => remote,
            Err(err) => {
                let class = classify_error(&err);
                return handle_review_infra_or_retry(cfg, guard, &err, class).await;
            }
        };
        let mirror = match BareMirror::ensure(
            &runner,
            &cfg,
            &target.repository.owner,
            &target.repository.repo,
            &remote,
            &target.base_ref,
        )
        .await
        {
            Ok(mirror) => mirror,
            Err(err) => {
                let class = classify_error(&err);
                return handle_review_infra_or_retry(cfg, guard, &err, class).await;
            }
        };
        match ReviewWorktree::create_review(&runner, &mirror, &run_id, &target).await {
            Ok(wt) => wt,
            Err(err) => {
                let class = classify_error(&err);
                return handle_review_infra_or_retry(cfg, guard, &err, class).await;
            }
        }
    };
    guard.attach_worktree(worktree.clone()).await;
    if let Some(quarantine) = &quarantine {
        guard.attach_quarantine(quarantine.clone()).await;
    }

    // 4. Compute the merge-base diff: review scope is
    //    ALWAYS `git diff <merge_base> <head_sha>`. The capped raw
    //    runner stores at most the prompt budget + 1 byte while
    //    draining the rest, so an oversize PR is skipped from
    //    `stdout_truncated` alone — the full diff is never
    //    buffered, and the prompt builder never sees a partial diff.
    let worktree_arg = worktree.path.to_string_lossy().into_owned();
    let diff_output = match runner
        .run_args_raw_capped(
            "review-diff",
            [
                "-C",
                worktree_arg.as_str(),
                "diff",
                target.merge_base.as_str(),
                target.head_sha.as_str(),
            ],
            MAX_REVIEW_DIFF_BYTES + 1,
        )
        .await
    {
        Ok(out) => out,
        Err(err) => {
            let class = classify_error(&err);
            return handle_review_infra_or_retry(cfg, guard, &err, class).await;
        }
    };
    if diff_output.cancelled {
        let err = CaduceusError::Cancelled;
        let class = classify_error(&err);
        return handle_review_infra_or_retry(cfg, guard, &err, class).await;
    }
    if diff_output.timed_out || diff_output.status != Some(0) {
        let err = CaduceusError::Git {
            operation: "review-diff",
            stderr: diff_output.stderr,
        };
        let class = classify_error(&err);
        return handle_review_infra_or_retry(cfg, guard, &err, class).await;
    }
    if diff_output.stdout_truncated {
        emit_oversized_pr_skip(
            &target.repository.full_name(),
            target.pull_request,
            &target.head_sha,
            diff_output.stdout.len(),
            MAX_REVIEW_DIFF_BYTES,
        );
        guard
            .finish_skip("oversized review diff (deterministically unreviewable)")
            .await?;
        return Ok(TickOutcome::Processed);
    }
    let diff = String::from_utf8_lossy(&diff_output.stdout).into_owned();

    // 5. Assemble the PR discussion window (oldest → newest, capped;
    //    the prompt builder tail-samples over its budget).
    let discussion = match fetch_review_discussion(
        client.as_ref(),
        &target.repository.owner,
        &target.repository.repo,
        target.pull_request,
    )
    .await
    {
        Ok(d) => d,
        Err(err) => {
            let class = classify_error(&err);
            return handle_review_infra_or_retry(cfg, guard, &err, class).await;
        }
    };

    // 6. Build the review prompt. An oversized diff is NOT an error:
    //    deterministically unreviewable → direct skip,
    //    never the retry path.
    let prompt_input = ReviewPromptInput {
        target: &target,
        pr: &pr,
        diff: &diff,
        // Minimal repo-context assembly: an empty section
        // renders as a header-only block; per-file excerpt sampling
        // is an extension seam.
        repo_context: "",
        discussion: &discussion,
        instruction: cfg.review().map(|r| r.instruction.as_str()).unwrap_or(""),
    };
    let prompt = match build_review_prompt(&prompt_input) {
        Ok(ReviewPromptOutcome::Bounded { prompt }) => prompt,
        Ok(ReviewPromptOutcome::Oversized { diff_bytes, budget }) => {
            emit_oversized_pr_skip(
                &target.repository.full_name(),
                target.pull_request,
                &target.head_sha,
                diff_bytes,
                budget,
            );
            guard
                .finish_skip("oversized review diff (deterministically unreviewable)")
                .await?;
            return Ok(TickOutcome::Processed);
        }
        Err(err) => {
            let class = classify_error(&err);
            return handle_review_infra_or_retry(cfg, guard, &err, class).await;
        }
    };
    if let Err(err) = write_prompt(&worktree.path, &prompt) {
        let class = classify_error(&err);
        return handle_review_infra_or_retry(cfg, guard, &err, class).await;
    }

    // 7. Capture the pre-run control-file digests.
    let pre_digests = match capture_control_file_digests(&worktree.path) {
        Ok(d) => d,
        Err(err) => {
            let class = classify_error(&err);
            return handle_review_infra_or_retry(cfg, guard, &err, class).await;
        }
    };

    // 8. Dispatch through the configured executor (OCI in production;
    //    the same trait-object seam as the issue path). When
    //    cancel_on_merge is on, run on a child token and spawn a
    //    merge watcher that cancels only this run on Merged.
    let self_exe = match std::env::current_exe() {
        Ok(p) => p,
        Err(err) => {
            let err = CaduceusError::Worktree {
                context: "tick",
                stderr: format!("current_exe: {err}"),
            };
            let class = classify_error(&err);
            return handle_review_infra_or_retry(cfg, guard, &err, class).await;
        }
    };
    let cancel_merged = crate::infra::config::cancel_on_merge(&cfg);
    let (spec_cancel, merge_watch) = if cancel_merged {
        let run_cancel = cancellation.child_token();
        let interval_secs = cfg
            .review()
            .map(|ar| ar.merge_poll_interval_seconds)
            .unwrap_or(crate::infra::config::DEFAULT_MERGE_POLL_INTERVAL_SECONDS);
        let watch = super::merge_watch::spawn(
            Arc::clone(&client),
            target.repository.owner.clone(),
            target.repository.repo.clone(),
            target.pull_request,
            run_cancel.clone(),
            std::time::Duration::from_secs(interval_secs),
        );
        (run_cancel, Some(watch))
    } else {
        (cancellation.clone(), None)
    };
    let spec = crate::executor::ExecutorSpec {
        self_exe,
        target: crate::executor::WorkTarget::PullRequest(target.clone()),
        worktree: worktree.path.clone(),
        run_id: run_id.clone(),
        // Reviews carry no issue context: the PR arm
        // passes `context_json` through to CADUCEUS_CONTEXT_JSON
        // verbatim, and the empty object is the documented default.
        context_json: "{}".to_string(),
        cancellation: spec_cancel,
    };
    emit_started(&target, &run_id);
    let exec_result = services.executor.run(&spec).await;
    let (merge_killed, merge_sha) = if let Some(watch) = merge_watch {
        watch.join.abort();
        let _ = watch.join.await;
        let killed = watch.killed.load(std::sync::atomic::Ordering::Acquire);
        let sha = watch.merge_commit_sha.lock().ok().and_then(|g| g.clone());
        (killed, sha)
    } else {
        (false, None)
    };
    let exec_outcome = match exec_result {
        Ok(o) => o,
        Err(err) => {
            let class = classify_error(&err);
            return handle_review_infra_or_retry(cfg, guard, &err, class).await;
        }
    };
    let supervisor_outcome = exec_outcome.outcome.clone();
    if supervisor_outcome.cancelled && merge_killed {
        emit_cancelled_pr_merged(&target, &run_id, merge_sha.as_deref());
        guard.finish_skip("review target gone: merged").await?;
        return Ok(TickOutcome::Processed);
    }
    if supervisor_outcome.timed_out
        || supervisor_outcome.cancelled
        || supervisor_outcome.disk_pressure
    {
        guard.finish_cancelled().await?;
        return Ok(TickOutcome::Cancelled);
    }
    let _ = services.clock.now();
    let host_result_path = exec_outcome.result_path.clone();

    // 9. Enforce the read-only contract on EVERY post-exit path,
    //    BEFORE result acceptance. A detected mutation is
    //    Terminal — the worktree is kept as forensic evidence.
    if let Err(err) =
        crate::repo::enforce_review_read_only(&runner, &worktree.path, &pre_digests).await
    {
        if matches!(err, CaduceusError::ReviewSourceMutation { .. }) {
            guard.finish_mutation_violation(&err).await?;
            return Ok(TickOutcome::Failed);
        }
        let class = classify_error(&err);
        return handle_review_infra_or_retry(cfg, guard, &err, class).await;
    }

    // 10. Read the worker result EXCLUSIVELY from the mode-correct
    //     path. No legacy fallback, no synthesized result:
    //     a missing/unparseable result is an execution failure
    //     through the retry budget. A `status: failure` document is a
    //     VALID parse whose execution failed → retry.
    let result = match crate::worker::parse_review_result_file(&host_result_path) {
        Ok(result) => result,
        Err(err) => {
            let err = enrich_missing_result_error(
                err,
                &supervisor_outcome,
                &host_result_path,
                guard.state_dir(),
                &run_id,
            );
            let class = classify_error(&err);
            return handle_review_infra_or_retry(cfg, guard, &err, class).await;
        }
    };
    if result.status == ExecutionStatus::Failure {
        let err = CaduceusError::Worker {
            context: "result",
            stderr: format!(
                "worker reported execution failure in {} (executor exit status {})",
                host_result_path.display(),
                supervisor_outcome.status
            ),
        };
        let class = classify_error(&err);
        return handle_review_infra_or_retry(cfg, guard, &err, class).await;
    }

    // 11. Persist the durable result: the history row is
    //     written BEFORE any publication. The 5.6 poller derives due
    //     finalizations from history + state, so no explicit enqueue
    //     is needed. The finalizer updates ReviewState and publishes
    //     the sticky comment.
    let result_json = match serde_json::to_string(&result) {
        Ok(json) => json,
        Err(err) => {
            let err = CaduceusError::Other(format!("serialize ReviewResultV1: {err}"));
            let class = classify_error(&err);
            return handle_review_infra_or_retry(cfg, guard, &err, class).await;
        }
    };
    let row = ReviewHistoryRow {
        review_run_id: run_id.clone(),
        repository: target.repository.clone(),
        pull_request: target.pull_request,
        head_sha: target.head_sha.clone(),
        review_generation: claimed.entry.review_generation,
        completed_at: services.clock.now(),
        result_json,
    };
    if let Err(err) = review_store.append_history(row) {
        let class = classify_error(&err);
        return handle_review_infra_or_retry(cfg, guard, &err, class).await;
    }

    // 11.5. Persist the completion observation BEFORE the terminal
    //      transition (gate finding 1). Discovery dedup reads
    //      `ReviewState.last_reviewed_head_sha`, which the
    //      finalizer only writes at publication. Without this write,
    //      the moment an entry completes (Done + history row) the NEXT
    //      tick's 5.5 re-admits the identical head SHA — generation
    //      bump + publication reset — `due_finalizations` suppresses
    //      the completed row, and the worker re-runs forever with no
    //      sticky comment ever published. Writing here makes dedup
    //      hold from completion onward: `save_review_state`
    //      CAS-rejects generation regressions, so a late-completing
    //      older run cannot regress the pointer; the
    //      finalizer's later saves are idempotent overwrites.
    if let Some(mut current) = review_store.review_state(&target.repository, target.pull_request)? {
        if current.review_generation == claimed.entry.review_generation {
            current.last_reviewed_head_sha = Some(target.head_sha.clone());
            current.last_reviewed_at = Some(services.clock.now());
            current.last_run_id = Some(run_id.clone());
            current.last_verdict = result.review.as_ref().map(|r| r.verdict);
            if let Err(err) = review_store.save_review_state(&current) {
                let class = classify_error(&err);
                return handle_review_infra_or_retry(cfg, guard, &err, class).await;
            }
        }
    }

    // 12. Terminal success: the entry moves to Done and the claim is
    //     released. The verdict drives the distinct completion event
    //     (`review_passed` vs `review_failed_verdict` — never
    //     conflatable with execution failure).
    guard.finish_done().await?;
    emit_worker_completed(&target, &run_id);
    match result.review.as_ref().map(|review| review.verdict) {
        Some(Verdict::Pass) => emit_passed(&target, &run_id),
        Some(Verdict::Fail) => emit_failed_verdict(&target, &run_id),
        // status == Success guarantees `review` is present (the
        // Validator enforces the iff-rule at parse time).
        None => {}
    }
    Ok(TickOutcome::Processed)
}

/// In-process engine dispatch: fork runs
/// read the quarantine clone as their mirror; other runs ensure
/// the bare mirror and fetch the head SHA (unavailable SHA
/// routes through the existing skip handler). No worktree is
/// materialised and no worker runs — prep + tools resolve
/// everything by OID against the mirror. Success persists the
/// result exactly like the worker path (history row before
/// the terminal transition, completion observation, then
/// `finish_done` + verdict events). There is no lease
/// heartbeat for review runs to service during the engine
/// awaits (the guard claim is in-memory; worker runs await
/// identically).
/// Abort and await the merge watch: every exit path after
/// spawn must stop it — dropping the JoinHandle would detach a
/// poller that outlives the claim until the tick token fires.
async fn stop_merge_watch(merge_watch: &mut Option<super::merge_watch::MergeWatch>) {
    if let Some(watch) = merge_watch.take() {
        watch.join.abort();
        let _ = watch.join.await;
    }
}

async fn merge_skip_if_killed(
    merge_watch: &mut Option<super::merge_watch::MergeWatch>,
    guard: &mut ReviewRunGuard,
    target: &ReviewTarget,
    run_id: &str,
) -> CaduceusResult<bool> {
    let killed = merge_watch
        .as_ref()
        .is_some_and(|w| w.killed.load(std::sync::atomic::Ordering::Acquire));
    if !killed {
        return Ok(false);
    }
    if let Some(watch) = merge_watch.take() {
        watch.join.abort();
        let _ = watch.join.await;
        let sha = watch.merge_commit_sha.lock().ok().and_then(|g| g.clone());
        emit_cancelled_pr_merged(target, run_id, sha.as_deref());
    }
    guard.finish_skip("review target gone: merged").await?;
    Ok(true)
}

/// Coalesced capabilities flush for one tick claim.
///
/// Created after the chat client is seeded; dropped exactly
/// once on every exit path out of `run_review_claim_in_process`
/// (success, engine error, infra routing — including unwind).
/// The flush is synchronous, so `Drop` performs it without
/// awaiting: re-read the stored file, field-merge this run's
/// live readbacks and strike signal, persist once. Every
/// failure warns and leaves the review outcome untouched —
/// cache IO never becomes a review failure.
struct CapabilityFlushGuard {
    state_dir: PathBuf,
    client: Arc<crate::llm::client::ReqwestChatClient>,
    entries: Vec<crate::llm::capabilities::TickCapabilityEntry>,
    strike_signal: u32,
    finder_model: String,
}

impl Drop for CapabilityFlushGuard {
    fn drop(&mut self) {
        if self.entries.is_empty() {
            return;
        }
        let now = Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string();
        let mut entries = std::mem::take(&mut self.entries);
        for entry in &mut entries {
            entry.live_level = self.client.model_ladder_level(&entry.model);
            entry.now.clone_from(&now);
        }
        // The strike signal describes finder behaviour — scoped
        // to the finder-model entry only; the verifier entry
        // flushes with zero.
        crate::llm::capabilities::apply_finder_strike_scope(
            &mut entries,
            &self.finder_model,
            self.strike_signal,
        );
        let path = crate::llm::capabilities::capabilities_path(&self.state_dir);
        let stored = crate::llm::capabilities::load_capabilities(&path);
        match crate::llm::capabilities::merge_tick_flush(&stored, &entries) {
            None => {
                tracing::warn!(
                    target: "caduceus",
                    event = "llm_capabilities_persist_refused",
                    "capabilities persist refused: stored schema is newer than supported"
                );
            }
            Some(file) => {
                if let Err(err) = crate::llm::capabilities::save_capabilities(&path, &file) {
                    tracing::warn!(
                        target: "caduceus",
                        event = "llm_capabilities_persist_failed",
                        error = %err,
                        "capabilities flush failed; review outcome unchanged"
                    );
                }
            }
        }
    }
}

/// Loop budgets for one review run: bucket derivation from
/// the prep bundle's reviewable file count and churn, with
/// the worker-timeout deadline. Single construction seam so
/// the (files, churn) argument order is pinned by test
/// (`loop_budgets_for_prep_uses_churn_not_only_file_count`).
pub fn loop_budgets_for_prep(
    prep: &crate::review::engine::prep::PrepBundle,
    deadline: std::time::Instant,
    preset: BudgetPreset,
    limits: &ExpertLimits,
) -> crate::review::engine::r#loop::LoopBudgets {
    crate::review::engine::r#loop::LoopBudgets {
        deadline: Some(deadline),
        ..crate::review::engine::r#loop::LoopBudgets::bucketed(
            prep.changed_files.len(),
            prep.reviewable_churn(),
            preset,
            limits,
        )
    }
}

fn resolved_loop_budgets_for_review(
    cfg: &Config,
    prep: &crate::review::engine::prep::PrepBundle,
    model: &str,
    deadline: std::time::Instant,
) -> crate::review::engine::r#loop::LoopBudgets {
    let mut budgets = loop_budgets_for_prep(
        prep,
        deadline,
        crate::infra::config::review_budget_preset(cfg),
        &crate::infra::config::review_expert_limits(cfg),
    );
    let (max_prompt_tokens, source) =
        crate::infra::config::resolve_finder_max_prompt_tokens(cfg, model);
    budgets.max_prompt_tokens = max_prompt_tokens;
    if matches!(source, crate::infra::config::ContextWindowSource::Default) {
        tracing::info!(
            event = "finder_context_window_resolved",
            model = %model,
            max_prompt_tokens,
            ?source,
            "using default context window fallback for finder prompt limit"
        );
    } else {
        tracing::info!(
            event = "finder_context_window_resolved",
            model = %model,
            max_prompt_tokens,
            ?source,
            "resolved finder prompt limit"
        );
    }
    budgets
}

/// Record a successful engine outcome on the LLM circuit.
/// Fail-soft like the capability flush: a
/// poisoned/sick circuit store warns and never alters the
/// claim outcome. `binding` is `None` at test seams that do
/// not exercise the circuit.
fn record_llm_success(
    binding: &Option<crate::daemon::tick::llm_circuit::LlmProbeBinding>,
    clock: &dyn crate::daemon::orchestration::Clock,
) {
    let Some(binding) = binding else { return };
    let store = match binding.store.lock() {
        Ok(guard) => guard,
        Err(err) => {
            tracing::warn!(
                target: "caduceus",
                event = "llm_circuit_lock_poisoned",
                origin = %binding.origin,
                error = %err,
                "LLM circuit success not recorded; store mutex poisoned"
            );
            return;
        }
    };
    if let Err(err) =
        crate::daemon::tick::llm_circuit::observe_success(&store, clock, &binding.origin)
    {
        tracing::warn!(
            target: "caduceus",
            event = "llm_circuit_observe_failed",
            origin = %binding.origin,
            error = %err,
            "LLM circuit success not recorded"
        );
        return;
    }
    binding.disarm();
}

/// Record an LLM-originated engine failure. The
/// predicate is the caller's classification at this arm:
/// `Infrastructure` (provider 429/5xx exhaustion, transport) is
/// recorded; `Terminal` (refusal/config) and `Worker` (decode)
/// never count against the LLM circuit. Fail-soft like
/// [`record_llm_success`]. Zero-Ok partials reach here
/// with their dominant lane class instead of an error.
fn record_llm_failure(
    binding: &Option<crate::daemon::tick::llm_circuit::LlmProbeBinding>,
    clock: &dyn crate::daemon::orchestration::Clock,
    class: FailureClass,
) {
    let Some(binding) = binding else { return };
    if class != FailureClass::Infrastructure {
        tracing::debug!(
            target: "caduceus",
            event = "llm_circuit_not_recorded",
            origin = %binding.origin,
            class = ?class,
            "engine error is not LLM-infrastructure; circuit untouched"
        );
        return;
    }
    let store = match binding.store.lock() {
        Ok(guard) => guard,
        Err(err) => {
            tracing::warn!(
                target: "caduceus",
                event = "llm_circuit_lock_poisoned",
                origin = %binding.origin,
                error = %err,
                "LLM circuit failure not recorded; store mutex poisoned"
            );
            return;
        }
    };
    if let Err(err) = crate::daemon::tick::llm_circuit::observe_failure(
        &store,
        clock,
        &binding.origin,
        binding.probing,
    ) {
        tracing::warn!(
            target: "caduceus",
            event = "llm_circuit_observe_failed",
            origin = %binding.origin,
            error = %err,
            "LLM circuit failure not recorded"
        );
        return;
    }
    binding.disarm();
}

/// Zero-Ok detection over the published
/// pair: every lane accounted for as failed or skipped
/// (no Ok lane reported), mirroring the engine reap's
/// lane-order partition, AND the publish reviewed nothing
/// (findings empty). The findings gate keeps the
/// static-only and salvage posting shapes on their
/// earlier success+Done routes — only the nothing-reviewed
/// shape that the retired refusal owned inherits
/// failure routing. Returns the dominant scheduler
/// class — first failure in lane order (the retired
/// NoPublish source seat), all-skipped runs on the old
/// deadline-Other → Worker seat — or `None` for ordinary
/// publishes. The wire class strings are the closed
/// trio aligned with classify_error for lane-realistic
/// variants (synth::lane_failure_class).
fn zero_ok_dominant_class(
    lane_failures: &[crate::review::LaneFailureRecord],
    lane_skips: &[crate::review::engine::capture::CaptureLaneSkip],
    findings_empty: bool,
) -> Option<FailureClass> {
    if !findings_empty
        || lane_failures.len() + lane_skips.len() != crate::review::engine::lanes::LANES.len()
    {
        return None;
    }
    Some(match lane_failures.first() {
        Some(record) => match record.class.as_str() {
            "terminal" => FailureClass::Terminal,
            "infrastructure" => FailureClass::Infrastructure,
            _ => FailureClass::Worker,
        },
        None => FailureClass::Worker,
    })
}

/// Finish routing for a published zero-Ok partial:
/// the posting and history already landed; route the claim
/// exactly as the retired NoPublish Err arm did
/// ([`handle_review_infra_or_retry`] minus the quiet-skip
/// route, which no lane class can produce).
async fn finish_zero_ok_partial(
    cfg: &Config,
    guard: &mut ReviewRunGuard,
    target: &ReviewTarget,
    run_id: &str,
    class: FailureClass,
    degraded_text: &str,
) -> CaduceusResult<TickOutcome> {
    if class.is_terminal() {
        guard
            .finish_needs_attention(
                degraded_text,
                "terminal/unknown",
                crate::daemon::tick::TERMINAL_UNKNOWN_RECOVERY_HINT,
            )
            .await?;
        return Ok(TickOutcome::Failed);
    }
    if class.counts_against_retry_budget() {
        emit_execution_failed(target, run_id, degraded_text);
        let new_phase = guard
            .finish_retry(degraded_text, cfg.max_attempts_per_review)
            .await?;
        if new_phase == ReviewPhase::Queued {
            emit_retry_scheduled(target, run_id);
        }
        return Ok(map_review_phase_to_outcome(new_phase));
    }
    let now = Utc::now();
    let not_before = now + chrono::Duration::seconds(cfg.retry_backoff_seconds as i64);
    guard
        .finish_infrastructure(degraded_text, not_before)
        .await?;
    Ok(TickOutcome::Failed)
}

#[allow(clippy::too_many_arguments)]
async fn run_review_claim_in_process(
    cfg: Config,
    services: &Services,
    client: Arc<Client>,
    review_store: &ReviewStore,
    claimed: ClaimedReview,
    guard: &mut ReviewRunGuard,
    cancellation: CancellationToken,
    pr: &crate::github::pr::PullRequestDetail,
    resolve_remote: RemoteResolver,
    // Dispatch-admitted LLM circuit binding; the engine
    // outcome is recorded through it after `run_engine`.
    llm_binding: Option<crate::daemon::tick::llm_circuit::LlmProbeBinding>,
) -> CaduceusResult<TickOutcome> {
    use crate::daemon::orchestration::FailureClass;
    use crate::review::engine::prep::{build_prep_timed, prior_findings_from, PrepInputs};
    use crate::review::engine::tools::RepoTools;
    use crate::review::engine::{run_engine, EngineInputs};

    let target = claimed.entry.target.clone();
    let run_id = guard.run_id().to_string();
    let runner = services.git.clone();
    let run_cancel = cancellation.child_token();

    // Model is required at engine entry: a missing
    // model is an operator fault — explicitly Terminal, never
    // retried into a budget burn.
    let model = match cfg.llm.require_model() {
        Ok(model) => model.to_string(),
        Err(err) => {
            // Name the fault in the log before
            // the terminal return (the claim cycle was previously
            // silent — queued → needs_attention with no event).
            tracing::error!(
                event = "review_model_unavailable",
                run_id = guard.run_id(),
                "LLM model is required for the in-process engine (set CADUCEUS_LLM_MODEL); review terminally failed until configured"
            );
            return handle_review_infra_or_retry(cfg, guard, &err, FailureClass::Terminal).await;
        }
    };

    // Verifier model resolved beside the finder model:
    // unresolvable or malformed takes the same Terminal route
    // before prep burns effort — never a silent fallback to
    // unverified. (`require_verifier_model` falls back to the
    // base model and shape-gates the resolved value, so
    // after `require_model` succeeds the err arm is
    // defensive parity, handled identically.)
    let verifier_model = match cfg.llm.require_verifier_model() {
        Ok(verifier_model) => verifier_model.to_string(),
        Err(err) => {
            return handle_review_infra_or_retry(cfg, guard, &err, FailureClass::Terminal).await;
        }
    };

    // Build the chat client before any git prep:
    // a base-URL/config fault is terminal-classified here, so
    // a bad value fails once instead of re-running prep on
    // every infra requeue. Per-request timeout is the code
    // constant; the run deadline below is run_timeout_seconds.
    let chat_client = match crate::llm::client::ReqwestChatClient::new(
        &cfg.llm,
        crate::llm::client::LLM_REQUEST_TIMEOUT,
    ) {
        Ok(client) => client,
        Err(err) => {
            let class = classify_error(&err);
            return handle_review_infra_or_retry(cfg, guard, &err, class).await;
        }
    };
    #[cfg(feature = "test-seams")]
    let chat_client = match services.llm_retry_base_delay {
        Some(delay) => chat_client.with_base_delay(delay),
        None => chat_client,
    };
    let chat_client = Arc::new(chat_client);

    // Seed the client ladder from persisted capability rows
    // and arm the coalesced flush guard: dropped on
    // every exit path below (success, engine error, infra
    // routing), it persists this run's live bumps and strikes
    // exactly once. Derivation-keyed lookup for the configured
    // origin only; a rotated key orphans rows by design and
    // seeds nothing.
    let _capability_flush = {
        use crate::llm::capabilities as caps;
        let loaded = caps::load_capabilities(&caps::capabilities_path(guard.state_dir()));
        if let Some(warning) = &loaded.warning {
            tracing::warn!(
                target: "caduceus",
                event = "llm_capabilities_load",
                warning = %warning,
                "capabilities cache load degraded; seeding empty"
            );
        }
        // One derivation for both dispatch arms: the
        // OCI arm stamps these same levels onto the worker
        // envelope instead of seeding a local client.
        for (seeded_model, level) in caps::seeded_levels(
            &loaded.file,
            cfg.llm.base_url.as_deref(),
            cfg.llm.api_key.as_deref(),
            &model,
            cfg.llm.verifier_model.as_deref(),
        ) {
            chat_client.seed_model_level(&seeded_model, level);
        }
        let mut entries = Vec::new();
        if let Some(origin) = cfg.llm.base_url.as_deref().and_then(caps::normalise_origin) {
            let fingerprint = caps::key_fingerprint(cfg.llm.api_key.as_deref());
            let mut seeded_models = vec![model.clone()];
            if let Some(verifier) = cfg
                .llm
                .verifier_model
                .as_deref()
                .map(str::trim)
                .filter(|verifier| !verifier.is_empty())
            {
                if verifier != model {
                    seeded_models.push(verifier.to_string());
                }
            }
            for seeded_model in seeded_models {
                let key = caps::row_key(&origin, &seeded_model, &fingerprint);
                let loaded_row = loaded.file.rows.get(&key).cloned();
                entries.push(caps::TickCapabilityEntry {
                    key,
                    origin: origin.clone(),
                    model: seeded_model,
                    loaded_row,
                    live_level: 0,
                    strike_signal: 0,
                    now: String::new(),
                });
            }
        }
        CapabilityFlushGuard {
            state_dir: guard.state_dir().to_path_buf(),
            client: Arc::clone(&chat_client),
            entries,
            // Interim finder-strike signal: the
            // real count — post-repair decode failures on a run
            // seeded below text tier — lands with 2.1 against
            // this same hand-off. Zero until then.
            strike_signal: 0,
            finder_model: model.clone(),
        }
    };

    // Merge watch parity with the OCI arm: a PR
    // merged mid-run cancels the engine promptly and the run
    // finishes skip instead of recording history.
    let mut merge_watch = if crate::infra::config::cancel_on_merge(&cfg) {
        let interval_secs = cfg
            .review()
            .map(|ar| ar.merge_poll_interval_seconds)
            .unwrap_or(crate::infra::config::DEFAULT_MERGE_POLL_INTERVAL_SECONDS);
        Some(super::merge_watch::spawn(
            Arc::clone(&client),
            target.repository.owner.clone(),
            target.repository.repo.clone(),
            target.pull_request,
            run_cancel.clone(),
            std::time::Duration::from_secs(interval_secs),
        ))
    } else {
        None
    };

    // Mirror: quarantine clone for forks (attached so terminal
    // routes tear it down), else ensure + fetch the head SHA.
    let quarantine = ForkQuarantine::find_for_target(guard.state_dir(), &target);
    let mirror = if let Some(quarantine) = &quarantine {
        guard.attach_quarantine(quarantine.clone()).await;
        quarantine.as_bare_mirror()
    } else {
        let remote = match resolve_remote(&target.repository.owner, &target.repository.repo) {
            Ok(remote) => remote,
            Err(err) => {
                if merge_skip_if_killed(&mut merge_watch, guard, &target, &run_id).await? {
                    return Ok(TickOutcome::Processed);
                }
                stop_merge_watch(&mut merge_watch).await;
                let class = classify_error(&err);
                return handle_review_infra_or_retry(cfg, guard, &err, class).await;
            }
        };
        let mirror = match BareMirror::ensure(
            &runner,
            &cfg,
            &target.repository.owner,
            &target.repository.repo,
            &remote,
            &target.base_ref,
        )
        .await
        {
            Ok(mirror) => mirror,
            Err(err) => {
                if merge_skip_if_killed(&mut merge_watch, guard, &target, &run_id).await? {
                    return Ok(TickOutcome::Processed);
                }
                stop_merge_watch(&mut merge_watch).await;
                let class = classify_error(&err);
                return handle_review_infra_or_retry(cfg, guard, &err, class).await;
            }
        };
        if let Err(err) = mirror.fetch_sha(&runner, &target.head_sha).await {
            if merge_skip_if_killed(&mut merge_watch, guard, &target, &run_id).await? {
                return Ok(TickOutcome::Processed);
            }
            stop_merge_watch(&mut merge_watch).await;
            let class = classify_error(&err);
            return handle_review_infra_or_retry(cfg, guard, &err, class).await;
        }
        mirror
    };

    let discussion = match fetch_review_discussion(
        client.as_ref(),
        &target.repository.owner,
        &target.repository.repo,
        target.pull_request,
    )
    .await
    {
        Ok(d) => d,
        Err(err) => {
            if merge_skip_if_killed(&mut merge_watch, guard, &target, &run_id).await? {
                return Ok(TickOutcome::Processed);
            }
            stop_merge_watch(&mut merge_watch).await;
            let class = classify_error(&err);
            return handle_review_infra_or_retry(cfg, guard, &err, class).await;
        }
    };

    // Prior findings from the most recent other-head history
    // row. A corrupt blob degrades to empty + trace —
    // never fails prep.
    let prior_findings = {
        let rows = review_store
            .history_for_pull_request(&target.repository, target.pull_request)
            .unwrap_or_default();
        match rows
            .iter()
            .rev()
            .find(|row| row.head_sha != target.head_sha)
        {
            Some(row) => match crate::review::parse_review_result_any(&row.result_json) {
                Ok(previous) => prior_findings_from(&previous),
                Err(err) => {
                    tracing::warn!(
                        target: "caduceus",
                        event = "review_prior_history_unparsable",
                        repo = target.repository.full_name(),
                        pr = target.pull_request,
                        error = %err,
                        "prior history row unparsable; continuing with no prior findings"
                    );
                    Vec::new()
                }
            },
            None => Vec::new(),
        }
    };

    let (prep, prep_timings) = match build_prep_timed(
        &mirror,
        &runner,
        &target,
        PrepInputs {
            pr_title: pr.title.as_deref().unwrap_or(""),
            pr_body: pr.body.as_deref().unwrap_or(""),
            discussion: &discussion,
            prior_findings,
            cancel: Some(&run_cancel),
            max_changed_files: crate::infra::config::review_max_changed_files(&cfg),
        },
    )
    .await
    {
        Ok(pair) => pair,
        Err(err) => {
            if merge_skip_if_killed(&mut merge_watch, guard, &target, &run_id).await? {
                return Ok(TickOutcome::Processed);
            }
            stop_merge_watch(&mut merge_watch).await;
            let class = classify_error(&err);
            return handle_review_infra_or_retry(cfg, guard, &err, class).await;
        }
    };

    let tools = match RepoTools::new(
        mirror.clone(),
        runner.clone(),
        &target.merge_base,
        &target.head_sha,
    )
    .await
    {
        Ok(tools) => tools,
        Err(err) => {
            if merge_skip_if_killed(&mut merge_watch, guard, &target, &run_id).await? {
                return Ok(TickOutcome::Processed);
            }
            stop_merge_watch(&mut merge_watch).await;
            let class = classify_error(&err);
            return handle_review_infra_or_retry(cfg, guard, &err, class).await;
        }
    };

    emit_started(&target, &run_id);
    let started_at = services.clock.now();
    let budgets = resolved_loop_budgets_for_review(
        &cfg,
        &prep,
        &model,
        std::time::Instant::now() + std::time::Duration::from_secs(cfg.run_timeout_seconds),
    );
    let engine_result = run_engine(
        &*chat_client,
        &prep,
        &tools,
        &EngineInputs {
            voice_cfg: &cfg,
            secret: cfg.llm.api_key.clone(),
            instruction: cfg
                .review()
                .and_then(|r| (!r.instruction.trim().is_empty()).then(|| r.instruction.clone())),
            model,
            verifier_model,
            cancel: Some(run_cancel),
            use_tools: true,
            budgets,
            coverage_nudge_prototype: false,
            started_at: Some(started_at),
            // Stamped by the engine at completion;
            // sampling here would pre-date the run itself.
            finished_at: None,
            prep_timings: Some(prep_timings),
        },
    )
    .await;
    // Record the LLM outcome at the engine arm,
    // BEFORE any merge-kill return — the engine outcome is real
    // provider signal even when the claim then skips as merged
    // Success is recorded
    // here too, so a later GitHub publish failure never counts
    // against the LLM circuit. Fail-soft: recording never
    // alters the claim outcome.
    // A nothing-reviewed zero-Ok engine Ok
    // (see zero_ok_dominant_class) is the honest partial —
    // it publishes below, but it is NOT provider success:
    // record by the dominant lane class (first failure in
    // lane order, the old NoPublish source seat) so the
    // circuit keeps the earlier nothing-reviewed semantics.
    let zero_ok_class = match &engine_result {
        Ok((result, capture)) => {
            let findings_empty = result
                .review
                .as_ref()
                .is_none_or(|review| review.findings.is_empty());
            zero_ok_dominant_class(
                &result.meta.lane_failures,
                &capture.lane_skips,
                findings_empty,
            )
        }
        Err(_) => None,
    };
    match &engine_result {
        Ok(_) => match &zero_ok_class {
            Some(class) => record_llm_failure(&llm_binding, services.clock.as_ref(), class.clone()),
            None => record_llm_success(&llm_binding, services.clock.as_ref()),
        },
        Err(err) => record_llm_failure(&llm_binding, services.clock.as_ref(), classify_error(err)),
    }
    if merge_skip_if_killed(&mut merge_watch, guard, &target, &run_id).await? {
        return Ok(TickOutcome::Processed);
    }
    let (result, capture) = match engine_result {
        Ok(pair) => pair,
        Err(err) => {
            if merge_skip_if_killed(&mut merge_watch, guard, &target, &run_id).await? {
                return Ok(TickOutcome::Processed);
            }
            stop_merge_watch(&mut merge_watch).await;
            // Partial-capture persist precedes classification
            // and retry handling: a refused publication still
            // lands its strata record. Fail-soft like the Ok
            // path — a Skipped write warns and the original
            // error propagates unchanged.
            if let CaduceusError::NoPublish {
                capture: Some(partial),
                ..
            } = &err
            {
                // Full provenance: stamp the regime on a
                // clone — the partial is borrowed out of
                // the error, and this seam only persists
                // in-process captures.
                let mut partial = partial.clone();
                partial.execution_regime = Some("in_process".to_string());
                match crate::review::engine::capture::persist_capture(
                    guard.state_dir(),
                    &partial,
                    &run_id,
                ) {
                    crate::review::engine::capture::CapturePersist::Written(_) => {}
                    crate::review::engine::capture::CapturePersist::Skipped(reason) => {
                        tracing::warn!(
                            target: "caduceus",
                            event = "capture_persist_skipped",
                            reason,
                            "partial capture record not persisted; original error propagates"
                        );
                    }
                }
            }
            let class = classify_error(&err);
            return handle_review_infra_or_retry(cfg, guard, &err, class).await;
        }
    };

    // Capture persistence is fail-soft and precedes the
    // history publish: an orphan capture on a later publish
    // failure is harmless (retention prunes it), while a blob
    // without its capture would be a sweep gap. A refused
    // write warns and never alters the publish path.
    // Full provenance: this seam stamps the in-process
    // regime (assembly leaves it absent).
    let mut capture = capture;
    capture.execution_regime = Some("in_process".to_string());
    match crate::review::engine::capture::persist_capture(guard.state_dir(), &capture, &run_id) {
        crate::review::engine::capture::CapturePersist::Written(_) => {}
        crate::review::engine::capture::CapturePersist::Skipped(reason) => {
            tracing::warn!(
                target: "caduceus",
                event = "capture_persist_skipped",
                reason,
                "capture record not persisted; blob publishes alone"
            );
        }
    }

    // Persist exactly like the worker path (steps 11/11.5/12):
    // history row first, completion observation, then Done.
    let result_json = match serde_json::to_string(&result) {
        Ok(json) => json,
        Err(err) => {
            let err = CaduceusError::Other(format!("serialize ReviewResult: {err}"));
            if merge_skip_if_killed(&mut merge_watch, guard, &target, &run_id).await? {
                return Ok(TickOutcome::Processed);
            }
            stop_merge_watch(&mut merge_watch).await;
            let class = classify_error(&err);
            return handle_review_infra_or_retry(cfg, guard, &err, class).await;
        }
    };
    let row = ReviewHistoryRow {
        review_run_id: run_id.clone(),
        repository: target.repository.clone(),
        pull_request: target.pull_request,
        head_sha: target.head_sha.clone(),
        review_generation: claimed.entry.review_generation,
        completed_at: services.clock.now(),
        result_json,
    };
    if let Err(err) = review_store.append_history(row) {
        if merge_skip_if_killed(&mut merge_watch, guard, &target, &run_id).await? {
            return Ok(TickOutcome::Processed);
        }
        stop_merge_watch(&mut merge_watch).await;
        let class = classify_error(&err);
        return handle_review_infra_or_retry(cfg, guard, &err, class).await;
    }
    let review_state = match review_store.review_state(&target.repository, target.pull_request) {
        Ok(state) => state,
        Err(err) => {
            if merge_skip_if_killed(&mut merge_watch, guard, &target, &run_id).await? {
                return Ok(TickOutcome::Processed);
            }
            stop_merge_watch(&mut merge_watch).await;
            let class = classify_error(&err);
            return handle_review_infra_or_retry(cfg, guard, &err, class).await;
        }
    };
    if let Some(mut current) = review_state {
        if current.review_generation == claimed.entry.review_generation {
            current.last_reviewed_head_sha = Some(target.head_sha.clone());
            current.last_reviewed_at = Some(services.clock.now());
            current.last_run_id = Some(run_id.clone());
            current.last_verdict = result.review.as_ref().map(|r| r.verdict);
            if let Err(err) = review_store.save_review_state(&current) {
                if merge_skip_if_killed(&mut merge_watch, guard, &target, &run_id).await? {
                    return Ok(TickOutcome::Processed);
                }
                stop_merge_watch(&mut merge_watch).await;
                let class = classify_error(&err);
                return handle_review_infra_or_retry(cfg, guard, &err, class).await;
            }
        }
    }
    // The zero-Ok partial published above
    // routes its claim by dominant lane class instead of
    // Done — infrastructure requeues with backoff, terminal
    // surfaces NeedsAttention, worker burns retry budget —
    // exactly the retired NoPublish Err arm's fan-out.
    if let Some(class) = zero_ok_class {
        stop_merge_watch(&mut merge_watch).await;
        let degraded_text = result.meta.degraded_reason.clone().unwrap_or_default();
        return finish_zero_ok_partial(&cfg, guard, &target, &run_id, class, &degraded_text).await;
    }
    if let Err(err) = guard.finish_done().await {
        stop_merge_watch(&mut merge_watch).await;
        return Err(err);
    }
    stop_merge_watch(&mut merge_watch).await;
    emit_worker_completed(&target, &run_id);
    match result.review.as_ref().map(|review| review.verdict) {
        Some(Verdict::Pass) => emit_passed(&target, &run_id),
        Some(Verdict::Fail) => emit_failed_verdict(&target, &run_id),
        None => {}
    }
    Ok(TickOutcome::Processed)
}

/// Binary OCI dispatch: the permanent
/// `engine: oci` host tail for the first-class binary
/// worker. Host-side prep mirrors the in-process arm
/// (mirror, discussion, prior findings, `build_prep_timed`), the
/// input envelope is serialized into the run output mount
/// before dispatch, the container runs `worker-run` over
/// the read-only mirror, and the result envelope is
/// intake-validated as untrusted input — capture
/// coherence, run binding, and host re-scrub all complete
/// before the capture persists or history publishes. A
/// missing/hostile envelope is a typed execution failure
/// through the retry budget, never an empty publish.
#[allow(clippy::too_many_arguments)]
async fn run_review_claim_oci_binary(
    cfg: Config,
    services: &Services,
    client: Arc<Client>,
    review_store: &ReviewStore,
    claimed: ClaimedReview,
    guard: &mut ReviewRunGuard,
    cancellation: CancellationToken,
    pr: &crate::github::pr::PullRequestDetail,
    resolve_remote: RemoteResolver,
    llm_binding: Option<crate::daemon::tick::llm_circuit::LlmProbeBinding>,
) -> CaduceusResult<TickOutcome> {
    use crate::daemon::orchestration::FailureClass;
    use crate::review::engine::prep::{build_prep_timed, prior_findings_from, PrepInputs};

    let target = claimed.entry.target.clone();
    let run_id = guard.run_id().to_string();
    let runner = services.git.clone();
    let run_cancel = cancellation.child_token();

    // Resolved model strings dispatched host-side (the worker
    // cross-checks them against the stanza emission);
    // a missing model is an operator fault — Terminal, exactly
    // like the in-process arm.
    let model = match cfg.llm.require_model() {
        Ok(model) => model.to_string(),
        Err(err) => {
            tracing::error!(
                event = "review_model_unavailable",
                run_id = guard.run_id(),
                "LLM model is required for the binary OCI engine (set CADUCEUS_LLM_MODEL); review terminally failed until configured"
            );
            return handle_review_infra_or_retry(cfg, guard, &err, FailureClass::Terminal).await;
        }
    };
    let verifier_model = match cfg.llm.require_verifier_model() {
        Ok(verifier_model) => verifier_model.to_string(),
        Err(err) => {
            return handle_review_infra_or_retry(cfg, guard, &err, FailureClass::Terminal).await;
        }
    };

    // Merge watch parity with the other arms: a PR merged
    // mid-run cancels the container promptly.
    let mut merge_watch = if crate::infra::config::cancel_on_merge(&cfg) {
        let interval_secs = cfg
            .review()
            .map(|ar| ar.merge_poll_interval_seconds)
            .unwrap_or(crate::infra::config::DEFAULT_MERGE_POLL_INTERVAL_SECONDS);
        Some(super::merge_watch::spawn(
            Arc::clone(&client),
            target.repository.owner.clone(),
            target.repository.repo.clone(),
            target.pull_request,
            run_cancel.clone(),
            std::time::Duration::from_secs(interval_secs),
        ))
    } else {
        None
    };

    // Mirror: quarantine clone for forks, else ensure + fetch
    // the head SHA (the container mounts this mirror read-only).
    let quarantine = ForkQuarantine::find_for_target(guard.state_dir(), &target);
    let mirror = if let Some(quarantine) = &quarantine {
        guard.attach_quarantine(quarantine.clone()).await;
        quarantine.as_bare_mirror()
    } else {
        let remote = match resolve_remote(&target.repository.owner, &target.repository.repo) {
            Ok(remote) => remote,
            Err(err) => {
                if merge_skip_if_killed(&mut merge_watch, guard, &target, &run_id).await? {
                    return Ok(TickOutcome::Processed);
                }
                stop_merge_watch(&mut merge_watch).await;
                let class = classify_error(&err);
                return handle_review_infra_or_retry(cfg, guard, &err, class).await;
            }
        };
        let mirror = match BareMirror::ensure(
            &runner,
            &cfg,
            &target.repository.owner,
            &target.repository.repo,
            &remote,
            &target.base_ref,
        )
        .await
        {
            Ok(mirror) => mirror,
            Err(err) => {
                if merge_skip_if_killed(&mut merge_watch, guard, &target, &run_id).await? {
                    return Ok(TickOutcome::Processed);
                }
                stop_merge_watch(&mut merge_watch).await;
                let class = classify_error(&err);
                return handle_review_infra_or_retry(cfg, guard, &err, class).await;
            }
        };
        if let Err(err) = mirror.fetch_sha(&runner, &target.head_sha).await {
            if merge_skip_if_killed(&mut merge_watch, guard, &target, &run_id).await? {
                return Ok(TickOutcome::Processed);
            }
            stop_merge_watch(&mut merge_watch).await;
            let class = classify_error(&err);
            return handle_review_infra_or_retry(cfg, guard, &err, class).await;
        }
        mirror
    };

    let discussion = match fetch_review_discussion(
        client.as_ref(),
        &target.repository.owner,
        &target.repository.repo,
        target.pull_request,
    )
    .await
    {
        Ok(d) => d,
        Err(err) => {
            if merge_skip_if_killed(&mut merge_watch, guard, &target, &run_id).await? {
                return Ok(TickOutcome::Processed);
            }
            stop_merge_watch(&mut merge_watch).await;
            let class = classify_error(&err);
            return handle_review_infra_or_retry(cfg, guard, &err, class).await;
        }
    };

    // Prior findings from the most recent other-head history
    // row; a corrupt blob degrades to empty + trace.
    let prior_findings = {
        let rows = review_store
            .history_for_pull_request(&target.repository, target.pull_request)
            .unwrap_or_default();
        match rows
            .iter()
            .rev()
            .find(|row| row.head_sha != target.head_sha)
        {
            Some(row) => match crate::review::parse_review_result_any(&row.result_json) {
                Ok(previous) => prior_findings_from(&previous),
                Err(err) => {
                    tracing::warn!(
                        target: "caduceus",
                        event = "review_prior_history_unparsable",
                        repo = target.repository.full_name(),
                        pr = target.pull_request,
                        error = %err,
                        "prior history row unparsable; continuing with no prior findings"
                    );
                    Vec::new()
                }
            },
            None => Vec::new(),
        }
    };

    let (prep, prep_timings) = match build_prep_timed(
        &mirror,
        &runner,
        &target,
        PrepInputs {
            pr_title: pr.title.as_deref().unwrap_or(""),
            pr_body: pr.body.as_deref().unwrap_or(""),
            discussion: &discussion,
            prior_findings,
            cancel: Some(&run_cancel),
            max_changed_files: crate::infra::config::review_max_changed_files(&cfg),
        },
    )
    .await
    {
        Ok(pair) => pair,
        Err(err) => {
            if merge_skip_if_killed(&mut merge_watch, guard, &target, &run_id).await? {
                return Ok(TickOutcome::Processed);
            }
            stop_merge_watch(&mut merge_watch).await;
            let class = classify_error(&err);
            return handle_review_infra_or_retry(cfg, guard, &err, class).await;
        }
    };

    // Serialize the input envelope host-side and write it into
    // the run output mount before dispatch (the probe preserves
    // pre-existing output-dir contents). The redaction secret
    // is never serialized (omit-and-disclose).
    let budgets = resolved_loop_budgets_for_review(
        &cfg,
        &prep,
        &model,
        std::time::Instant::now() + std::time::Duration::from_secs(cfg.run_timeout_seconds),
    );
    // Ladder seeds for the worker: same derivation the
    // in-process arm seeds from, loaded from the same caps
    // file the sandbox cannot read itself.
    let ladder_levels = {
        use crate::llm::capabilities as caps;
        let loaded = caps::load_capabilities(&caps::capabilities_path(guard.state_dir()));
        if let Some(warning) = &loaded.warning {
            tracing::warn!(
                target: "caduceus",
                event = "llm_capabilities_load",
                warning = %warning,
                "capabilities cache load degraded; seeding empty"
            );
        }
        caps::seeded_levels(
            &loaded.file,
            cfg.llm.base_url.as_deref(),
            cfg.llm.api_key.as_deref(),
            &model,
            cfg.llm.verifier_model.as_deref(),
        )
    };
    // Host-authoritative for the whole dispatch: the wire stamp the
    // worker gates under, the posture hash, and the persisted
    // capture's gate signal all read this one resolution.
    let host_gate_mode = crate::infra::config::review_gate_mode(&cfg);
    let input_envelope = crate::executor::oci_tail::WorkerInputEnvelope {
        prep,
        voice: crate::executor::oci_tail::WorkerVoiceWire {
            forbidden_strings: cfg.comment_forbidden_strings.clone(),
        },
        instruction: cfg
            .review()
            .and_then(|r| (!r.instruction.trim().is_empty()).then(|| r.instruction.clone())),
        budgets: {
            let mut wire =
                crate::executor::oci_tail::WorkerBudgetsWire::from_loop_budgets(&budgets);
            let host_ceiling = crate::infra::config::review_token_ceiling(&cfg);
            if host_ceiling != crate::infra::config::DEFAULT_TOKEN_CEILING {
                wire.review_token_ceiling = Some(host_ceiling);
            }
            // USD parity: stamp the host-resolved posture so the
            // worker engine enforces the same governor and stamps
            // the same meta as the trusted-host path (previously
            // OCI runs carried no USD ceiling and zero meta).
            wire.usd_ceiling_micro = crate::infra::config::review_usd_ceiling_micro(&cfg);
            wire.usd_rates = crate::infra::config::review_usd_rates(&cfg)
                .cloned()
                .unwrap_or_default();
            wire.usd_pricing_lookup = crate::infra::config::usd_pricing_lookup(&cfg);
            // Batching parity: stamp the host-resolved batching
            // switch so the worker engine runs the same
            // dispatch the host flag selects.
            wire.tool_batching = crate::infra::config::tool_batching(&cfg);
            // Parity: stamp the host-resolved coverage
            // posture so the worker engine nudges/guards the
            // same way the trusted-host path does.
            wire.coverage_token_nudge = crate::infra::config::coverage_token_nudge(&cfg);
            wire.saturation_clean_exit_guard =
                crate::infra::config::saturation_clean_exit_guard(&cfg);
            // Gate-mode parity: the worker gates under the host's
            // regime. Only the rollback rides the wire, so default
            // envelopes stay byte-identical to pre-mode envelopes.
            if host_gate_mode == crate::infra::config::GateMode::ConfidenceBands {
                wire.gate_mode = Some(host_gate_mode.as_str().to_string());
            }
            wire
        },
        merge_base_sha: target.merge_base.clone(),
        head_sha: target.head_sha.clone(),
        model,
        verifier_model,
        run_id: run_id.clone(),
        llm_ladder_levels: ladder_levels,
    };
    let output_dir = crate::executor::oci_tail::oci_run_output_dir(guard.state_dir(), &run_id);
    let prep_written = (|| -> CaduceusResult<()> {
        std::fs::create_dir_all(&output_dir).map_err(CaduceusError::Io)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&output_dir, std::fs::Permissions::from_mode(0o700));
        }
        crate::executor::oci_tail::write_prep_input_envelope(&output_dir, &input_envelope)
            .map(|_| ())
    })();
    if let Err(err) = prep_written {
        stop_merge_watch(&mut merge_watch).await;
        let class = classify_error(&err);
        return handle_review_infra_or_retry(cfg, guard, &err, class).await;
    }

    let self_exe = match std::env::current_exe() {
        Ok(p) => p,
        Err(err) => {
            let err = CaduceusError::Worktree {
                context: "tick",
                stderr: format!("current_exe: {err}"),
            };
            stop_merge_watch(&mut merge_watch).await;
            let class = classify_error(&err);
            return handle_review_infra_or_retry(cfg, guard, &err, class).await;
        }
    };
    let spec = crate::executor::ExecutorSpec {
        self_exe,
        target: crate::executor::WorkTarget::PullRequest(target.clone()),
        // Binary mode mounts `worktree` as the read-only mirror
        // host path (see `sandbox_spec::resolve_with_env`).
        worktree: mirror.path.clone(),
        run_id: run_id.clone(),
        context_json: "{}".to_string(),
        cancellation: run_cancel.clone(),
    };
    emit_started(&target, &run_id);
    let exec_result = services.executor.run(&spec).await;
    let (merge_killed, merge_sha) = if let Some(watch) = merge_watch.take() {
        watch.join.abort();
        let _ = watch.join.await;
        let killed = watch.killed.load(std::sync::atomic::Ordering::Acquire);
        let sha = watch.merge_commit_sha.lock().ok().and_then(|g| g.clone());
        (killed, sha)
    } else {
        (false, None)
    };
    let exec_outcome = match exec_result {
        Ok(o) => o,
        Err(err) => {
            let class = classify_error(&err);
            return handle_review_infra_or_retry(cfg, guard, &err, class).await;
        }
    };
    if exec_outcome.outcome.cancelled && merge_killed {
        emit_cancelled_pr_merged(&target, &run_id, merge_sha.as_deref());
        guard.finish_skip("review target gone: merged").await?;
        return Ok(TickOutcome::Processed);
    }
    if exec_outcome.outcome.timed_out
        || exec_outcome.outcome.cancelled
        || exec_outcome.outcome.disk_pressure
    {
        guard.finish_cancelled().await?;
        return Ok(TickOutcome::Cancelled);
    }

    // Intake the result envelope as untrusted input: size cap,
    // strict parse, run binding, inner v3 validation, capture
    // coherence, host re-scrub — all before anything persists.
    // Envelope scrub uses the effective worker key (dedicated
    // worker value if set, otherwise the host key the sandbox
    // copies into the worker slot).
    let worker_secret = effective_worker_llm_secret(&cfg);
    let expectation = crate::executor::oci_tail::EnvelopeExpectation {
        run_id: &run_id,
        head_sha: &target.head_sha,
        secret: worker_secret.as_deref(),
    };
    let validated = match crate::executor::oci_tail::parse_worker_output_envelope_file(
        &exec_outcome.result_path,
        &expectation,
    ) {
        Ok(validated) => validated,
        Err(err) => {
            let err = enrich_missing_result_error(
                err,
                &exec_outcome.outcome,
                &exec_outcome.result_path,
                guard.state_dir(),
                &run_id,
            );
            record_llm_failure(&llm_binding, services.clock.as_ref(), classify_error(&err));
            tracing::error!(
                target: "caduceus",
                event = "oci_binary_envelope_rejected",
                run_id = guard.run_id(),
                error = %err,
                "binary OCI result envelope rejected at intake; nothing persisted"
            );
            let class = classify_error(&err);
            return handle_review_infra_or_retry(cfg, guard, &err, class).await;
        }
    };
    let (result, capture) = (validated.result, validated.capture);

    // Version-skew guard: a pre-mode worker returns the old banded
    // gate's signal while the host resolves severity_verdict (default
    // envelopes omit budgets.gate_mode for wire compatibility). Reject
    // the envelope rather than persisting a mislabeled capture.
    if let Err(err) = crate::executor::oci_tail::check_gate_signal_skew(
        &capture,
        &result.meta,
        host_gate_mode.as_str(),
    ) {
        record_llm_failure(&llm_binding, services.clock.as_ref(), classify_error(&err));
        tracing::error!(
            target: "caduceus",
            event = "oci_binary_envelope_rejected",
            run_id = guard.run_id(),
            error = %err,
            "binary OCI result envelope rejected at intake (gate_signal skew); nothing persisted"
        );
        let class = classify_error(&err);
        return handle_review_infra_or_retry(cfg, guard, &err, class).await;
    }

    // LLM circuit recording parity with the in-process arm:
    // a validated envelope is real provider signal (a zero-Ok
    // partial records by its dominant lane class, not success).
    let findings_empty = result
        .review
        .as_ref()
        .is_none_or(|review| review.findings.is_empty());
    let zero_ok_class = zero_ok_dominant_class(
        &result.meta.lane_failures,
        &capture.lane_skips,
        findings_empty,
    );
    match &zero_ok_class {
        Some(class) => record_llm_failure(&llm_binding, services.clock.as_ref(), class.clone()),
        None => record_llm_success(&llm_binding, services.clock.as_ref()),
    }

    // Capture persistence is fail-soft and precedes the
    // history publish (in-process parity).
    let host_posture_sha256 = crate::review::engine::capture::config_posture_sha256_for_config(
        &cfg,
        &input_envelope.model,
        &input_envelope.verifier_model,
        crate::infra::config::coverage_token_nudge(&cfg),
        crate::infra::config::saturation_clean_exit_guard(&cfg),
        crate::infra::config::tool_batching(&cfg),
        host_gate_mode.as_str(),
    );
    match crate::executor::oci_tail::persist_envelope_capture(
        guard.state_dir(),
        &capture,
        &run_id,
        &crate::llm::client::route_class(cfg.llm.base_url.as_deref()),
        Some(prep_timings),
        exec_outcome.image_digest.as_deref(),
        exec_outcome.image_repo_digest.as_deref(),
        exec_outcome.image_pin_digest.as_deref(),
        Some(&host_posture_sha256),
        Some(host_gate_mode.as_str()),
    ) {
        crate::review::engine::capture::CapturePersist::Written(_) => {}
        crate::review::engine::capture::CapturePersist::Skipped(reason) => {
            tracing::warn!(
                target: "caduceus",
                event = "capture_persist_skipped",
                reason,
                "binary OCI capture record not persisted; blob publishes alone"
            );
        }
    }

    // Persist exactly like the in-process arm: history row
    // first, completion observation, then Done / zero-Ok route.
    let result_json = match serde_json::to_string(&result) {
        Ok(json) => json,
        Err(err) => {
            let err = CaduceusError::Other(format!("serialize ReviewResult: {err}"));
            let class = classify_error(&err);
            return handle_review_infra_or_retry(cfg, guard, &err, class).await;
        }
    };
    let row = ReviewHistoryRow {
        review_run_id: run_id.clone(),
        repository: target.repository.clone(),
        pull_request: target.pull_request,
        head_sha: target.head_sha.clone(),
        review_generation: claimed.entry.review_generation,
        completed_at: services.clock.now(),
        result_json,
    };
    if let Err(err) = review_store.append_history(row) {
        let class = classify_error(&err);
        return handle_review_infra_or_retry(cfg, guard, &err, class).await;
    }
    let review_state = match review_store.review_state(&target.repository, target.pull_request) {
        Ok(state) => state,
        Err(err) => {
            let class = classify_error(&err);
            return handle_review_infra_or_retry(cfg, guard, &err, class).await;
        }
    };
    if let Some(mut current) = review_state {
        if current.review_generation == claimed.entry.review_generation {
            current.last_reviewed_head_sha = Some(target.head_sha.clone());
            current.last_reviewed_at = Some(services.clock.now());
            current.last_run_id = Some(run_id.clone());
            current.last_verdict = result.review.as_ref().map(|r| r.verdict);
            if let Err(err) = review_store.save_review_state(&current) {
                let class = classify_error(&err);
                return handle_review_infra_or_retry(cfg, guard, &err, class).await;
            }
        }
    }
    if let Some(class) = zero_ok_class {
        let degraded_text = result.meta.degraded_reason.clone().unwrap_or_default();
        return finish_zero_ok_partial(&cfg, guard, &target, &run_id, class, &degraded_text).await;
    }
    guard.finish_done().await?;
    emit_worker_completed(&target, &run_id);
    match result.review.as_ref().map(|review| review.verdict) {
        Some(Verdict::Pass) => emit_passed(&target, &run_id),
        Some(Verdict::Fail) => emit_failed_verdict(&target, &run_id),
        None => {}
    }
    Ok(TickOutcome::Processed)
}

/// Assemble the PR discussion window for the prompt (section
/// 6): the PR's issue-comments, oldest → newest, capped at the same
/// retention limit as the issue path, rendered as
/// `@author:\n<body>\n\n` blocks. The prompt builder tail-samples
/// over `MAX_REVIEW_DISCUSSION_BYTES`, so no truncation happens here.
async fn fetch_review_discussion(
    client: &Client,
    owner: &str,
    repo: &str,
    pr_number: u64,
) -> CaduceusResult<String> {
    use crate::github::issue::{COMMENTS_PER_PAGE, MAX_RETAINED_COMMENTS};
    use crate::github::link_header::parse_next_link;
    use crate::github::poll::MAX_PAGES_PER_ENDPOINT;

    let hint = crate::review::RepositoryId::pagination_hint(owner, repo);
    let path =
        format!("/repos/{owner}/{repo}/issues/{pr_number}/comments?per_page={COMMENTS_PER_PAGE}");
    let mut url = Some(join_discussion_path(client, &path));
    let mut comments: Vec<crate::github::issue::IssueComment> = Vec::new();
    let mut pages = 0usize;
    let mut visited = std::collections::HashSet::new();
    while let Some(current) = url.take() {
        crate::github::link_header::remember_page_url(
            &mut visited,
            &current,
            &format!("PR {pr_number} discussion for {owner}/{repo}"),
        )?;
        if pages >= MAX_PAGES_PER_ENDPOINT {
            return Err(CaduceusError::Other(format!(
                "PR {pr_number} discussion for {owner}/{repo} exceeded {MAX_PAGES_PER_ENDPOINT} pages"
            )));
        }
        pages += 1;
        let response = client
            .get_url_with_identity(&current, crate::github::ACCEPT_VALUE, hint.as_ref())
            .await?;
        let wire: Vec<ReviewCommentWire> =
            serde_json::from_slice(&response.body).map_err(|err| {
                CaduceusError::Other(format!(
                    "PR {pr_number} discussion JSON parse for {owner}/{repo} page {pages}: {err}"
                ))
            })?;
        comments.extend(
            wire.into_iter()
                .map(|c| crate::github::issue::IssueComment {
                    author: c.user.and_then(|u| u.login).unwrap_or_default(),
                    body: c.body.unwrap_or_default(),
                    created_at: c.created_at.unwrap_or_else(Utc::now),
                }),
        );
        url = parse_next_link(client.base_url(), &response)?;
    }
    comments.sort_by_key(|c| c.created_at);
    if comments.len() > MAX_RETAINED_COMMENTS {
        let drop = comments.len() - MAX_RETAINED_COMMENTS;
        comments.drain(..drop);
    }
    let mut out = String::new();
    for comment in comments {
        use std::fmt::Write as _;
        let _ = writeln!(out, "@{}:\n{}\n", comment.author, comment.body);
    }
    Ok(out)
}

fn join_discussion_path(client: &Client, path: &str) -> url::Url {
    let (path_only, query) = path.split_once('?').unwrap_or((path, ""));
    let mut url = client.base_url().clone();
    url.set_path(path_only);
    if !query.is_empty() {
        url.set_query(Some(query));
    }
    url
}

/// Minimal wire shape for the PR discussion endpoint (the issue
/// path's `CommentWire` is private; PR comments share the same wire
/// contract — `user.login`, `body`, `created_at`).
#[derive(Clone, Debug, serde::Deserialize)]
struct ReviewCommentWire {
    #[serde(rename = "user")]
    user: Option<ReviewCommentUserWire>,
    body: Option<String>,
    created_at: Option<chrono::DateTime<chrono::Utc>>,
}

#[derive(Clone, Debug, serde::Deserialize)]
struct ReviewCommentUserWire {
    login: Option<String>,
}

/// Test seam: paginated PR discussion fetch used by the review engines.
#[cfg(feature = "test-seams")]
pub async fn fetch_review_discussion_for_tests(
    client: &Client,
    owner: &str,
    repo: &str,
    pr_number: u64,
) -> CaduceusResult<String> {
    fetch_review_discussion(client, owner, repo, pr_number).await
}

/// Test seam: the zero-Ok partial finish, mirroring
/// `finish_zero_ok_partial` exactly.
#[cfg(feature = "test-seams")]
pub async fn finish_zero_ok_partial_for_tests(
    cfg: Config,
    guard: &mut ReviewRunGuard,
    target: &ReviewTarget,
    run_id: &str,
    class: crate::daemon::orchestration::FailureClass,
    degraded_text: &str,
) -> CaduceusResult<TickOutcome> {
    finish_zero_ok_partial(&cfg, guard, target, run_id, class, degraded_text).await
}

/// Test seam: the review-side router with an explicit config,
/// mirroring the former issue-guard seam.
/// Public so integration tests can prove the routing
/// boundaries without owning a runtime.
#[cfg(feature = "test-seams")]
pub async fn handle_review_infra_or_retry_for_tests(
    cfg: Config,
    guard: &mut ReviewRunGuard,
    err: &CaduceusError,
    class: crate::daemon::orchestration::FailureClass,
) -> CaduceusResult<TickOutcome> {
    handle_review_infra_or_retry(cfg, guard, err, class).await
}

/// Test seam: the claim-side review dispatch with an injected git
/// remote resolver (mirror of `poll_review_step_for_tests`), so
/// integration tests drive the pipeline against a real local remote
/// without owning a GitHub-shaped `api_base`.
#[allow(clippy::too_many_arguments)]
#[cfg(feature = "test-seams")]
pub async fn run_review_claim_for_tests(
    cfg: Config,
    services: &Services,
    client: Arc<Client>,
    review_store: &ReviewStore,
    claimed: ClaimedReview,
    guard: &mut ReviewRunGuard,
    cancellation: CancellationToken,
    http_status: &mut Option<u16>,
    admit: crate::scheduler::Admission,
    resolve_remote: RemoteResolver,
) -> CaduceusResult<TickOutcome> {
    run_review_claim_for_tests_with_llm_binding(
        cfg,
        services,
        client,
        review_store,
        claimed,
        guard,
        cancellation,
        http_status,
        admit,
        resolve_remote,
        None,
    )
    .await
}

/// [`run_review_claim_for_tests`] with an explicit LLM circuit
/// binding.
#[allow(clippy::too_many_arguments)]
#[cfg(feature = "test-seams")]
pub async fn run_review_claim_for_tests_with_llm_binding(
    cfg: Config,
    services: &Services,
    client: Arc<Client>,
    review_store: &ReviewStore,
    claimed: ClaimedReview,
    guard: &mut ReviewRunGuard,
    cancellation: CancellationToken,
    http_status: &mut Option<u16>,
    admit: crate::scheduler::Admission,
    resolve_remote: RemoteResolver,
    llm_binding: Option<crate::daemon::tick::llm_circuit::LlmProbeBinding>,
) -> CaduceusResult<TickOutcome> {
    run_review_claim(
        cfg,
        services,
        client,
        review_store,
        claimed,
        guard,
        cancellation,
        http_status,
        admit,
        resolve_remote,
        llm_binding,
    )
    .await
}
