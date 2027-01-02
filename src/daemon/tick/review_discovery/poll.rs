//! The discovery loop: per-repo PR polling and admission.

use std::collections::BTreeMap;
use std::sync::Mutex;

use tracing::{info, warn};

use crate::daemon::orchestration::Clock;
use crate::daemon::tick::pr_surface::{self, PrListCache, RepoList};
use crate::github::{Client, RateLimitBudgetTier};
use crate::infra::config::Config;
use crate::infra::error::{CaduceusError, CaduceusResult};
use crate::repo::mirror::BareMirror;
use crate::review::RepositoryId;
use crate::scheduler::circuit::CircuitStore;
use crate::state::review::ReviewStore;
use crate::worktree::git_runner::GitRunner;

use super::ci_gate::{apply_ci_gate, CiGateOutcome};
use super::events::{
    emit_admitted, emit_discovered, emit_skipped_already_complete, emit_skipped_ci_failed,
    emit_skipped_draft, emit_stale_sha,
};
use super::held::read_held_shas;
use super::types::{ReviewDiscoveryStats, RowAction};
use super::ForkRemoteResolver;
use super::{admit_fork_target, admit_target, classify_discovery_row};

/// Per-repo PR discovery + admission.
///
/// Returns `Err` ONLY for step-level failures (rate limit while
/// listing; review-store write errors). Everything per-repo /
/// per-row is logged + counted.
///
/// `circuit` is the shared PR-surface breaker (`None` disables the
/// circuit — the legacy test seam). `cache` shares list outcomes with
/// the rerun listener so each slug is listed at most once per tick.
#[allow(clippy::too_many_arguments)] // discovery + PR-surface circuit
pub(crate) async fn poll_review_step(
    repos: &[String],
    client: &Client,
    cfg: &Config,
    review_store: &ReviewStore,
    runner: &GitRunner,
    resolve_remote: &dyn Fn(&str, &str) -> CaduceusResult<String>,
    resolve_fork_remote: &ForkRemoteResolver,
    circuit: Option<&Mutex<CircuitStore>>,
    clock: &dyn Clock,
    cache: &mut PrListCache,
) -> CaduceusResult<ReviewDiscoveryStats> {
    let ar = match cfg.review() {
        Some(ar) => ar,
        // Whole step gated on the presence of the `review:` block.
        None => return Ok(ReviewDiscoveryStats::default()),
    };

    let budget = cfg.max_reviews_per_tick;
    let mut stats = ReviewDiscoveryStats::default();
    // Held SHAs read once per repo via one snapshot (a read
    // path over the store, no direct file access).
    let mut mirrors: std::collections::BTreeMap<String, BareMirror> =
        std::collections::BTreeMap::new();
    let mut exhausted_repos = 0u32;
    let mut last_rate_limited: Option<CaduceusError> = None;

    for repo in repos {
        // Parse the `owner/repo` slug. Malformed slugs cannot happen
        // for validated config / API discovery, but a safety net
        // keeps the row classifier total.
        let Some((owner, name)) = repo.split_once('/') else {
            warn!(
                target: "caduceus",
                repo = repo,
                "review discovery: malformed repo slug; skipping"
            );
            stats.failed_repos += 1;
            continue;
        };

        let now = clock.now();
        let tier = client.rate_limit_budget_tier(owner, name, now);
        if matches!(
            tier,
            RateLimitBudgetTier::Exhausted | RateLimitBudgetTier::ReserveForPublish
        ) {
            client.warn_rate_limit_shed(
                owner,
                name,
                now,
                tier,
                "skipping PR discovery for this repository",
            );
            if tier == RateLimitBudgetTier::Exhausted {
                exhausted_repos += 1;
            }
            continue;
        }
        let conserve = tier == RateLimitBudgetTier::Conserve;
        if conserve {
            client.warn_rate_limit_shed(
                owner,
                name,
                now,
                tier,
                "skipping red-CI rechecks for this repository",
            );
        }

        let pulls = match pr_surface::list_or_skip(
            repo,
            owner,
            name,
            client,
            circuit,
            clock,
            cache,
            "review discovery",
        )
        .await
        {
            Ok(RepoList::Pulls(pulls)) => {
                stats.repos_polled += 1;
                pulls
            }
            Ok(RepoList::SkippedOpen) => {
                stats.repos_circuit_open += 1;
                continue;
            }
            Ok(RepoList::FailedTransient) => {
                stats.failed_repos += 1;
                continue;
            }
            Err(err @ CaduceusError::RateLimited { .. }) => {
                last_rate_limited = Some(err);
                exhausted_repos += 1;
                continue;
            }
            Err(err) => return Err(err),
        };

        // Prune stale rejections for this repo from the successful
        // open-PR list before any row is classified. A malformed
        // row (no number) disables missing-PR pruning for this poll
        // so a partial list can never drop live rejections.
        let repo_id = RepositoryId {
            owner: owner.to_string(),
            repo: name.to_string(),
        };
        let mut open_pr_heads: BTreeMap<u64, Option<String>> = BTreeMap::new();
        let mut allow_prune_missing_prs = true;
        for row in &pulls {
            match row.number {
                Some(number) => {
                    let head = row
                        .head
                        .as_ref()
                        .and_then(|head| head.sha.as_deref())
                        .filter(|sha| !sha.is_empty())
                        .map(str::to_string);
                    open_pr_heads.insert(number, head);
                }
                None => {
                    allow_prune_missing_prs = false;
                }
            }
        }
        let pruned = review_store.prune_ci_rejections_for_repo(
            &repo_id,
            &open_pr_heads,
            allow_prune_missing_prs,
        )?;
        if pruned > 0 {
            stats.pruned_ci_rejections += pruned as u32;
            info!(
                target: "caduceus",
                repo = repo,
                pruned,
                "review discovery: pruned stale CI rejections"
            );
        }

        for row in &pulls {
            // Budget check BEFORE any per-row work so an exhausted
            // budget does no git work. Deferred candidates are
            // re-discovered next tick - no `review_discovered` event
            // for them.
            if budget != 0 && stats.admitted >= budget {
                stats.budget_exhausted = true;
                break;
            }

            let Some(pr_number) = row.number else {
                stats.malformed += 1;
                continue;
            };

            // Held SHAs for this (repo, pr): active queue entries +
            // the completed-review pointer + (when gated) CI
            // rejections. Read per row through the
            // store's public read API.
            let held = read_held_shas(review_store, owner, name, pr_number, ar.require_ci_pass)?;

            let decision = classify_discovery_row(row, ar, &held);

            // Emit the stale observation BEFORE the action event so
            // the log reads chronologically.
            if let Some((previous, observed)) = &decision.stale {
                emit_stale_sha(repo, pr_number, previous, observed);
                stats.stale_observed += 1;
            }

            let ci_recheck_head = decision.action == RowAction::RecheckCi;
            match decision.action {
                RowAction::Admit | RowAction::RecheckCi => {
                    if ci_recheck_head
                        && (conserve
                            || ci_backoff_active(
                                review_store,
                                owner,
                                name,
                                pr_number,
                                &decision.head_sha,
                                clock.now(),
                                row.updated_at,
                            )?)
                    {
                        emit_skipped_ci_failed(repo, pr_number, &decision.head_sha);
                        stats.skipped_ci_failed += 1;
                        continue;
                    }
                    // CI gate: before any git work and before
                    // `review_discovered`. Pending / failure do not
                    // consume the admission budget and must not look
                    // like a discovery (mirrors draft/fork skips).
                    match apply_ci_gate(
                        client,
                        review_store,
                        ar,
                        owner,
                        name,
                        repo,
                        pr_number,
                        &decision.head_sha,
                        ci_recheck_head,
                        clock.now(),
                        row.updated_at,
                        &mut stats,
                    )
                    .await
                    {
                        Ok(CiGateOutcome::Admit) => {}
                        Ok(CiGateOutcome::Skipped) => continue,
                        Err(err @ CaduceusError::RateLimited { .. }) => {
                            last_rate_limited = Some(err);
                            exhausted_repos += 1;
                            break;
                        }
                        Err(err) => return Err(err),
                    }

                    emit_discovered(repo, pr_number, &decision.head_sha);
                    stats.discovered += 1;

                    // Lazy mirror bootstrap: only when this repo
                    // has at least one candidate that passed
                    // eligibility + budget.
                    let mirror = match mirrors.get(repo) {
                        Some(m) => m,
                        None => {
                            let remote = match resolve_remote(owner, name) {
                                Ok(remote) => remote,
                                Err(err) => {
                                    warn!(
                                        target: "caduceus",
                                        error = %err,
                                        repo = repo,
                                        "review discovery: remote resolve failed; skipping repo"
                                    );
                                    stats.failed_repos += 1;
                                    break;
                                }
                            };
                            match BareMirror::ensure(
                                runner,
                                cfg,
                                owner,
                                name,
                                &remote,
                                &decision.base_ref,
                            )
                            .await
                            {
                                Ok(m) => {
                                    mirrors.insert(repo.to_string(), m);
                                    mirrors.get(repo).expect("just inserted")
                                }
                                Err(err) => {
                                    warn!(
                                        target: "caduceus",
                                        error = %err,
                                        repo = repo,
                                        "review discovery: mirror ensure failed; skipping repo"
                                    );
                                    stats.failed_repos += 1;
                                    break;
                                }
                            }
                        }
                    };

                    let repository_id = RepositoryId {
                        owner: owner.to_string(),
                        repo: name.to_string(),
                    };
                    match admit_target(
                        runner,
                        mirror,
                        review_store,
                        &repository_id,
                        pr_number,
                        &decision.head_sha,
                        &decision.base_sha,
                        &decision.base_ref,
                    )
                    .await
                    {
                        Ok(true) => {
                            emit_admitted(repo, pr_number, &decision.head_sha);
                            stats.admitted += 1;
                        }
                        Ok(false) => {
                            // A concurrent admission won the race or
                            // the SHAs were unavailable. Debug
                            // log, no event.
                            info!(
                                target: "caduceus",
                                repo = repo,
                                pr = pr_number,
                                "review discovery: target already present; skipping"
                            );
                        }
                        Err(err) => {
                            // per-row isolation: git errors from the
                            // admission itself (mirror fetch, merge
                            // base - including `HeadShaUnavailable`)
                            // log + count + continue. Only
                            // store/state write errors (from
                            // `enqueue_review`) and cancellation
                            // propagate as step-level so the call
                            // site can classify them.
                            match err {
                                CaduceusError::HeadShaUnavailable { .. } => {
                                    stats.skipped_unavailable_sha += 1;
                                    info!(
                                        target: "caduceus",
                                        repo = repo,
                                        pr = pr_number,
                                        "review discovery: head SHA unavailable; skipping (next poll retries)"
                                    );
                                }
                                // Git transport / merge-base failure
                                // for this target only (e.g. unrelated
                                // histories): the next poll retries.
                                CaduceusError::Git { .. } => {
                                    warn!(
                                        target: "caduceus",
                                        error = %err,
                                        repo = repo,
                                        pr = pr_number,
                                        "review discovery: admission failed; skipping target"
                                    );
                                    stats.failed_admissions += 1;
                                }
                                // Store/state write errors and
                                // cancellation are step-level.
                                other => return Err(other),
                            }
                        }
                    }
                }
                RowAction::SkipDraft => {
                    emit_skipped_draft(repo, pr_number, &decision.head_sha);
                    stats.skipped_draft += 1;
                }
                RowAction::SkipFork { head_repo } => {
                    crate::github::fork_gate::emit_fork_gate_skip(
                        repo,
                        pr_number,
                        head_repo.as_deref(),
                    );
                    stats.skipped_fork += 1;
                }
                RowAction::AdmitFork { head_repo } => {
                    // CI gate: before any quarantine clone and
                    // before `review_discovered`.
                    let ci_recheck_fork =
                        held.ci_rejected.iter().any(|sha| sha == &decision.head_sha);
                    if ci_recheck_fork
                        && (conserve
                            || ci_backoff_active(
                                review_store,
                                owner,
                                name,
                                pr_number,
                                &decision.head_sha,
                                clock.now(),
                                row.updated_at,
                            )?)
                    {
                        emit_skipped_ci_failed(repo, pr_number, &decision.head_sha);
                        stats.skipped_ci_failed += 1;
                        continue;
                    }
                    match apply_ci_gate(
                        client,
                        review_store,
                        ar,
                        owner,
                        name,
                        repo,
                        pr_number,
                        &decision.head_sha,
                        ci_recheck_fork,
                        clock.now(),
                        row.updated_at,
                        &mut stats,
                    )
                    .await
                    {
                        Ok(CiGateOutcome::Admit) => {}
                        Ok(CiGateOutcome::Skipped) => continue,
                        Err(err @ CaduceusError::RateLimited { .. }) => {
                            last_rate_limited = Some(err);
                            exhausted_repos += 1;
                            break;
                        }
                        Err(err) => return Err(err),
                    }

                    emit_discovered(repo, pr_number, &decision.head_sha);
                    stats.discovered += 1;

                    let repository_id = RepositoryId {
                        owner: owner.to_string(),
                        repo: name.to_string(),
                    };

                    // The fork URL comes from the resolver seam (the
                    // daemon wires the GitHub REST `repos/{owner}/
                    // {repo}` lookup; tests wire local fixtures). An
                    // unresolvable fork is a per-row skip with the
                    // existing unavailable-SHA event — the next poll
                    // retries.
                    let Some(fork_url) = resolve_fork_remote(&repository_id, &head_repo).await
                    else {
                        stats.skipped_unavailable_sha += 1;
                        info!(
                            target: "caduceus",
                            repo = repo,
                            pr = pr_number,
                            fork_repo = head_repo,
                            "review discovery: fork remote unresolvable; skipping (next poll retries)"
                        );
                        continue;
                    };

                    // Base URL for the trusted-origin clone. Same
                    // repo-level failure contract as mirror ensure.
                    let base_url = match resolve_remote(owner, name) {
                        Ok(remote) => remote,
                        Err(err) => {
                            warn!(
                                target: "caduceus",
                                error = %err,
                                repo = repo,
                                "review discovery: remote resolve failed; skipping repo"
                            );
                            stats.failed_repos += 1;
                            break;
                        }
                    };

                    match admit_fork_target(
                        runner,
                        review_store,
                        &repository_id,
                        pr_number,
                        &decision.head_sha,
                        &decision.base_sha,
                        &decision.base_ref,
                        &head_repo,
                        &fork_url,
                        &base_url,
                    )
                    .await
                    {
                        Ok(true) => {
                            emit_admitted(repo, pr_number, &decision.head_sha);
                            stats.admitted += 1;
                        }
                        Ok(false) => {
                            info!(
                                target: "caduceus",
                                repo = repo,
                                pr = pr_number,
                                "review discovery: fork target already present; skipping"
                            );
                        }
                        Err(err) => match err {
                            CaduceusError::HeadShaUnavailable { .. } => {
                                stats.skipped_unavailable_sha += 1;
                                info!(
                                    target: "caduceus",
                                    repo = repo,
                                    pr = pr_number,
                                    "review discovery: fork head SHA unavailable; skipping (next poll retries)"
                                );
                            }
                            CaduceusError::Git { .. } => {
                                warn!(
                                    target: "caduceus",
                                    error = %err,
                                    repo = repo,
                                    pr = pr_number,
                                    "review discovery: fork admission failed; skipping target"
                                );
                                stats.failed_admissions += 1;
                            }
                            other => return Err(other),
                        },
                    }
                }
                RowAction::SkipAlreadyComplete => {
                    emit_skipped_already_complete(repo, pr_number, &decision.head_sha);
                    stats.skipped_already_complete += 1;
                }
                RowAction::Ineligible => {
                    stats.ineligible += 1;
                }
                RowAction::Malformed { reason } => {
                    warn!(
                        target: "caduceus",
                        repo = repo,
                        reason = reason,
                        "review discovery: malformed PR row; skipping"
                    );
                    stats.malformed += 1;
                }
            }
        }
    }
    if let Some(err) =
        step_rate_limited_if_spent(repos, client, clock, exhausted_repos, last_rate_limited)
    {
        return Err(err);
    }
    Ok(stats)
}

/// Return step-level [`CaduceusError::RateLimited`] when at least
/// one repo exhausted and no valid watched repo remains in a
/// non-exhausted bucket. Headerless secondary limits fall back to
/// `exhausted_repos >= valid_repos`. Reset wait is the minimum
/// across exhausted repos so a later window cannot oversleep a
/// sooner recovery.
fn step_rate_limited_if_spent(
    repos: &[String],
    client: &Client,
    clock: &dyn Clock,
    exhausted_repos: u32,
    last_rate_limited: Option<CaduceusError>,
) -> Option<CaduceusError> {
    if exhausted_repos == 0 {
        return None;
    }
    let now = clock.now();
    let valid: Vec<(&str, &str)> = repos
        .iter()
        .filter_map(|repo| repo.split_once('/'))
        .collect();
    if valid.is_empty() {
        return last_rate_limited;
    }
    let any_open = valid.iter().any(|(owner, name)| {
        client.rate_limit_budget_tier(owner, name, now) != RateLimitBudgetTier::Exhausted
    });
    if any_open && (exhausted_repos as usize) < valid.len() {
        return None;
    }
    let mut reset_at = u64::MAX;
    let mut limit = None;
    for (owner, name) in &valid {
        if client.rate_limit_budget_tier(owner, name, now) != RateLimitBudgetTier::Exhausted {
            continue;
        }
        reset_at = reset_at.min(client.rate_limit_reset_after(owner, name, now));
        if limit.is_none() {
            limit = client
                .rate_limit_for_repo_at(owner, name, now)
                .and_then(|info| info.limit);
        }
    }
    if reset_at == u64::MAX {
        if let Some(CaduceusError::RateLimited {
            reset_at: live_reset,
            limit: live_limit,
            ..
        }) = last_rate_limited
        {
            return Some(CaduceusError::RateLimited {
                reset_at: live_reset,
                remaining: 0,
                limit: live_limit,
            });
        }
        reset_at = 60;
    }
    Some(CaduceusError::RateLimited {
        reset_at,
        remaining: 0,
        limit,
    })
}

fn ci_backoff_active(
    review_store: &ReviewStore,
    owner: &str,
    name: &str,
    pr_number: u64,
    head_sha: &str,
    now: chrono::DateTime<chrono::Utc>,
    pr_updated_at: Option<chrono::DateTime<chrono::Utc>>,
) -> CaduceusResult<bool> {
    let repository = RepositoryId {
        owner: owner.to_string(),
        repo: name.to_string(),
    };
    Ok(review_store
        .ci_rejection(&repository, pr_number, head_sha)?
        .is_some_and(|row| row.backoff_active_for(now, pr_updated_at)))
}
