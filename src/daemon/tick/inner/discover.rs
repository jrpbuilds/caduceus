//! Tick phase: watched-repo discovery and issue polling
//! (steps 4-5), then auto-review discovery, the rerun listener,
//! and the publication-finalize poll (steps 5.5-5.6). Extracted
//! mechanically from `tick_inner`; the original early returns in
//! [`discover_and_poll`] are encoded as [`DiscoverOutcome::Done`]
//! (non-fatal) or a propagated `Err` (fatal), exactly as before.

use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use chrono::{DateTime, Utc};
use tokio_util::sync::CancellationToken;
use tracing::info;

use crate::daemon::orchestration::{classify_error, Services};
use crate::daemon::tick::awaiting_review::{finish_tick_failure, finish_tick_outcome, poll_repo};
use crate::daemon::tick::per_claim::Outcome304;
use crate::daemon::tick::pr_surface::PrListCache;
use crate::daemon::tick::{review_discovery, review_finalize_step, review_rerun};
use crate::github::poll::discover_watched_repos;
use crate::github::Client;
use crate::infra::config::Config;
use crate::infra::error::{CaduceusError, CaduceusResult};
use crate::scheduler::circuit::CircuitStore;
use crate::state::meta::{CadenceGate, MetaStore, TickOutcome};
use crate::state::queue::StateStore;
use crate::worktree::GitRunner;

/// Result of [`discover_and_poll`]: either the tick already
/// finished (the original early return, with the finish recording
/// done inside the phase), or discovery/polling succeeded.
pub(super) enum DiscoverOutcome {
    Done(TickOutcome),
    Ready {
        client: Arc<Client>,
        repos: Vec<String>,
        any_304: bool,
        any_200: bool,
    },
}

pub(super) async fn discover_and_poll(
    cfg: &Config,
    services: &Services,
    gate: &CadenceGate,
    meta: &MetaStore,
    now: DateTime<Utc>,
    store: &Arc<StateStore>,
) -> CaduceusResult<DiscoverOutcome> {
    // 4. Build the GitHub client and discover watched repos.
    let client: Arc<Client> = Arc::clone(services.github.inner());
    let repos = match discover_watched_repos(client.as_ref(), cfg).await {
        Ok(repos) => repos,
        Err(err) => {
            let class = classify_error(&err);
            // Rate-limit and other non-fatal infrastructure
            // errors must return `Ok` with the matching
            // `TickOutcome` so the cron contract's exit-0
            // mapping applies. The observation is already
            // persisted by `finish_tick_failure`.
            if let Some(outcome) = class.non_fatal_outcome() {
                finish_tick_failure(gate, now, cfg, meta, class, Some(&err))?;
                return Ok(DiscoverOutcome::Done(outcome));
            }
            finish_tick_failure(gate, now, cfg, meta, class, Some(&err))?;
            return Err(err);
        }
    };
    if repos.is_empty() {
        finish_tick_outcome(
            gate,
            meta,
            now,
            TickOutcome::IdleEmpty,
            None,
            cfg.poll_interval_seconds,
            None,
        )?;
        return Ok(DiscoverOutcome::Done(TickOutcome::IdleEmpty));
    }

    // 5. Poll for the two trigger labels and enqueue summaries.
    let mut any_304 = false;
    let mut any_200 = false;
    let mut last_error: Option<CaduceusError> = None;
    for repo in &repos {
        match poll_repo(repo, &client, cfg, store.as_ref()).await {
            Ok(Outcome304(true)) => {
                any_304 = true;
            }
            Ok(Outcome304(false)) => {
                any_200 = true;
            }
            Err(err) => {
                last_error = Some(err);
                break;
            }
        }
    }
    if let Some(err) = last_error {
        let class = classify_error(&err);
        // Same cron-contract rule: rate-limit and other
        // non-fatal errors return `Ok` with the matching
        // outcome so the CLI's exit-0 mapping applies.
        if let Some(outcome) = class.non_fatal_outcome() {
            finish_tick_failure(gate, now, cfg, meta, class, Some(&err))?;
            return Ok(DiscoverOutcome::Done(outcome));
        }
        finish_tick_failure(gate, now, cfg, meta, class, Some(&err))?;
        return Err(err);
    }
    Ok(DiscoverOutcome::Ready {
        client,
        repos,
        any_304,
        any_200,
    })
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn review_discovery_and_finalize(
    cfg: &Config,
    services: &Services,
    state_dir: &Path,
    client: Arc<Client>,
    repos: &[String],
    circuit_store: &Mutex<CircuitStore>,
    use_sqlite: bool,
    cancellation: CancellationToken,
) -> (
    Option<CaduceusError>,
    Option<Arc<crate::state::review::ReviewStore>>,
) {
    // 5.5. Auto Review PR discovery + admission.
    //      Runs only when `auto_review.enabled` (and not in dry run).
    //      Per-repo failures log-and-continue; a step-level error is
    //      classified, logged, and folded into the tick's final
    //      `last_error` / `http_status` — the drain below ALWAYS runs
    //      (AC2/AC3). Never returns early.
    let mut pr_step_error: Option<CaduceusError> = None;
    let ar_enabled = cfg.auto_review().map(|ar| ar.enabled).unwrap_or(false);
    let mut review_store_open: Option<Result<crate::state::review::ReviewStore, CaduceusError>> =
        None;
    if ar_enabled && !cfg.dry_run {
        let review_store = if use_sqlite {
            crate::state::review::ReviewStore::open_sqlite(state_dir)
        } else {
            crate::state::review::ReviewStore::open(state_dir)
        };
        match review_store {
            Ok(review_store) => {
                let runner = GitRunner::new(cfg);
                let resolve = |owner: &str, repo: &str| {
                    crate::worktree::git_https_remote(&cfg.api_base, owner, repo)
                };
                // Resolver seam: maps the fork's `owner/repo` to
                // the fork's git URL for the quarantine fetch via the
                // GitHub REST `repos/{owner}/{repo}` lookup
                // (clone_url). `None` (404/5xx/parse) skips the row
                // with the unavailable-SHA event; the next poll
                // retries. Only ever called for rows the policy
                // already admitted as `AdmitFork`.
                let resolve_fork_remote = {
                    let client = Arc::clone(&client);
                    move |_repository: &crate::review::RepositoryId, head_repo: &str| {
                        let client = Arc::clone(&client);
                        let head_repo = head_repo.to_string();
                        let fut: Pin<Box<dyn Future<Output = Option<String>> + Send + 'static>> =
                            Box::pin(async move {
                                let path = format!("/repos/{head_repo}");
                                let response =
                                    match client.get(&path, crate::github::ACCEPT_VALUE).await {
                                        Ok(response) => response,
                                        Err(_) => return None,
                                    };
                                let repo: serde_json::Value =
                                    match serde_json::from_slice(&response.body) {
                                        Ok(repo) => repo,
                                        Err(_) => return None,
                                    };
                                repo.get("clone_url")
                                    .and_then(|url| url.as_str())
                                    .map(str::to_string)
                            });
                        fut
                    }
                };
                // Shared PR-list outcome cache: discovery and the
                // rerun listener each see the same per-repo result so
                // a slug is listed at most once per tick (#455).
                let mut pr_list_cache = PrListCache::new();
                match review_discovery::poll_review_step(
                    repos,
                    &client,
                    cfg,
                    &review_store,
                    &runner,
                    &resolve,
                    &resolve_fork_remote,
                    Some(circuit_store),
                    services.clock.as_ref(),
                    &mut pr_list_cache,
                )
                .await
                {
                    Ok(stats) => info!(?stats, "review discovery complete"),
                    Err(err) => {
                        let class = classify_error(&err);
                        tracing::warn!(
                            error = %err, ?class,
                            "review discovery failed; continuing to drain"
                        );
                        pr_step_error = Some(err);
                    }
                }
                // 5.55. Trusted-comment re-review listener:
                // a `/caduceus review` comment from an
                //      allowlisted author enqueues an explicit
                //      re-review of the current head SHA. Runs only
                //      when discovery itself succeeded — a
                //      rate-limited or store-broken discovery makes
                //      the listener's extra HTTP pointless (it would
                //      fail identically). Per-repo/PR failures
                //      log-and-continue; a step-level error folds into
                //      the tick's final `last_error` without aborting
                //      the drain below.
                if pr_step_error.is_none() {
                    match review_rerun::poll_rerun_step(
                        repos,
                        &client,
                        cfg,
                        &review_store,
                        &runner,
                        &resolve,
                        Some(circuit_store),
                        services.clock.as_ref(),
                        &mut pr_list_cache,
                    )
                    .await
                    {
                        Ok(stats) => info!(?stats, "review rerun listener complete"),
                        Err(err) => {
                            let class = classify_error(&err);
                            tracing::warn!(
                                error = %err, ?class,
                                "review rerun listener failed; continuing to drain"
                            );
                            pr_step_error = Some(err);
                        }
                    }
                }
                // Keep the open store for the 5.6 publication poll.
                review_store_open = Some(Ok(review_store));
            }
            Err(err) => {
                tracing::warn!(
                    error = %err,
                    "review store open failed; skipping PR discovery"
                );
                review_store_open = Some(Err(err));
                pr_step_error = review_store_open
                    .as_mut()
                    .and_then(|slot| slot.as_mut().err())
                    .map(|e| {
                        // Classify from the display form; the original
                        // moves into the 5.6 match arm below.
                        CaduceusError::Other(e.to_string())
                    });
            }
        }
    }

    // 5.6. Review publication finalization poll:
    // resume-safe FSM for the sticky PR comment. Runs only
    //      when `auto_review.enabled` (and not in dry run), after PR
    //      discovery. Per-entry failures are logged + counted inside
    //      the poll (isolation mirrors); the tick NEVER returns
    //      early — the drain below always runs.
    if ar_enabled && !cfg.dry_run {
        match review_store_open {
            Some(Ok(ref review_store)) => {
                match review_finalize_step::poll_publication_step(
                    &client,
                    cfg,
                    review_store,
                    cancellation.clone(),
                )
                .await
                {
                    Ok(stats) => info!(?stats, "review publication finalize complete"),
                    Err(err) => {
                        let class = classify_error(&err);
                        tracing::warn!(
                            error = %err, ?class,
                            "review publication poll failed; continuing to drain"
                        );
                        if pr_step_error.is_none() {
                            pr_step_error = Some(err);
                        }
                    }
                }
            }
            Some(Err(ref err)) => {
                tracing::warn!(
                    error = %err,
                    "review store open failed; skipping publication finalize"
                );
            }
            None => {}
        }
    }

    // The review store (when 5.5 opened one) feeds the review-claim
    // drain below; a failed open just disables the review arm — 5.5
    // already logged it and folded the error into the tick's
    // `last_error` slots (AC3: the drain never starves).
    let review_store: Option<Arc<crate::state::review::ReviewStore>> = match review_store_open {
        Some(Ok(store)) => Some(Arc::new(store)),
        _ => None,
    };
    (pr_step_error, review_store)
}
