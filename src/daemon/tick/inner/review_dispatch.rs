//! Tick phase: the review-claim dispatch loop and the fork-
//! quarantine orphan sweep (steps 6.5a-6.5b). Extracted
//! mechanically from `tick_inner`; the quarantine sweep stays
//! inside the `review_store` arm exactly as before.

use std::path::Path;
use std::sync::{Arc, Mutex};

use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use tracing::info;
use ulid::Ulid;

use crate::daemon::orchestration::{classify_error, ReviewRunGuard, Services};
use crate::daemon::tick::llm_circuit;
use crate::daemon::tick::per_review::{
    handle_review_infra_or_retry, run_review_claim, RemoteResolver,
};
use crate::daemon::tick::run::fold_joined;
use crate::github::Client;
use crate::infra::config::Config;
use crate::infra::error::{CaduceusError, CaduceusResult};
use crate::scheduler::circuit::{AdmissionResult, CircuitState, CircuitStore};
use crate::scheduler::Pool;
use crate::state::meta::TickOutcome;

#[allow(clippy::too_many_arguments)]
pub(super) async fn dispatch_reviews(
    cfg: &Config,
    services: Arc<Services>,
    pool: Arc<Pool>,
    cancellation: CancellationToken,
    client: Arc<Client>,
    circuit_store: Arc<Mutex<CircuitStore>>,
    state_dir: &Path,
    set: &mut JoinSet<(CaduceusResult<TickOutcome>, Option<u16>)>,
    review_store: Option<Arc<crate::state::review::ReviewStore>>,
    mut http_status: Option<u16>,
    mut last_error: Option<CaduceusError>,
    worker_parallelism: usize,
    folded_outcome: &mut TickOutcome,
) -> CaduceusResult<(Option<u16>, Option<CaduceusError>)> {
    // Review-claim drain (strict
    //      phase order): claim eligible review
    //      entries through the SAME worker pool (`pool.admit` — never
    //      bypassed) and SAME JoinSet, counting against
    //      `max_reviews_per_tick`. Runs
    //      only when a `review:` block && !dry_run (the review
    //      store exists only then; mirror of the 5.5 gate). Each
    //      iteration mirrors the issue arm: circuit probe → pool
    //      admit → spawn `run_review_claim`; the same JoinSet cap
    //      keeps `in_flight <= worker_parallelism`.
    if let Some(review_store) = review_store.as_ref() {
        let review_store: Arc<crate::state::review::ReviewStore> = Arc::clone(review_store);
        let max_reviews_per_tick = cfg.max_reviews_per_tick;
        let review_runner = services.git.clone();
        // The review claim derives the git remote exactly like the
        // discovery step: from `cfg.api_base` (mirror of
        // the 5.5 resolver). Tests drive the seam directly with a
        // file:// resolver.
        let resolve_remote: RemoteResolver = {
            let api_base = cfg.api_base.clone();
            Arc::new(move |owner: &str, repo: &str| {
                crate::worktree::git_https_remote(&api_base, owner, repo)
            })
        };
        // LLM-provider circuit origin: normalised
        // once per tick with the identical derivation capability
        // seeding uses in-claim. `None` (unset or unnormalisable
        // `base_url`) skips the gate — the client build inside
        // the claim faults Terminal on the same inputs, so
        // skipping never admits a claim the client would reject
        // differently (see `llm_circuit` module doc).
        let llm_origin: Option<String> = cfg
            .llm
            .base_url
            .as_deref()
            .and_then(crate::llm::capabilities::normalise_origin);
        let mut processed_review: u32 = 0;

        'review_dispatch: loop {
            // Per-tick review claim cap: bounds how
            // many review entries one tick will claim. 0 ==
            // unbounded.
            if max_reviews_per_tick != 0 && processed_review >= max_reviews_per_tick {
                break 'review_dispatch;
            }
            // 6.5a.1. Acquire the next eligible review entry. The
            //         caller (`tick_inner`) holds `scheduler.lock`
            //         for the whole tick, so no re-acquire here;
            //         the store's own exclusive section serialises
            //         the claim against peer processes.
            let run_id_candidate = Ulid::generate().to_string();
            let clock_now = services.clock.now();
            let claimed = match review_store.acquire_next_review(
                &run_id_candidate,
                std::process::id(),
                clock_now,
            )? {
                Some(c) => c,
                None => break 'review_dispatch,
            };
            // Count the claim immediately (same discipline as the
            // issue arm): circuit-blocked and pool-saturated entries
            // still consume quota so a flood cannot starve real work.
            processed_review += 1;

            let log_path = state_dir.join("processor.log");
            let mut guard = ReviewRunGuard::new(
                claimed.claim.clone(),
                Arc::clone(&review_store),
                log_path,
                claimed.entry.target.clone(),
                review_runner.clone(),
            );

            // 6.5a.2. Circuit-breaker probe (same shape as the issue
            //         arm, keyed on the repository full name). Peek
            //         without stamping: Open→HalfOpen and stale
            //         HalfOpen marks wait until pool admission.
            let repo_key = claimed.entry.target.repository.full_name();
            let peek = {
                let store = match circuit_store.lock() {
                    Ok(store) => store,
                    Err(_) => {
                        let err = CaduceusError::Other(
                            "circuit mutex poisoned during review admit".into(),
                        );
                        requeue_claimed(cfg, &mut guard, &err).await?;
                        if last_error.is_none() {
                            last_error = Some(err);
                        }
                        continue 'review_dispatch;
                    }
                };
                peek_dispatch_circuits(&store, services.clock.as_ref(), &repo_key)
            };
            let (repo_admit, provider_admit, repo_probing, provider_probing) = match peek {
                Ok(v) => v,
                Err(err) => {
                    requeue_claimed(cfg, &mut guard, &err).await?;
                    if last_error.is_none() {
                        last_error = Some(err);
                    }
                    continue 'review_dispatch;
                }
            };

            let circuit_blocked = matches!(
                (&repo_admit, &provider_admit),
                (
                    AdmissionResult::CircuitOpen { .. } | AdmissionResult::MaxDegradedAgeExceeded,
                    _
                ) | (
                    _,
                    AdmissionResult::CircuitOpen { .. } | AdmissionResult::MaxDegradedAgeExceeded
                )
            );

            if circuit_blocked {
                let err = CaduceusError::CircuitOpen {
                    scope: "repository",
                    scope_id: repo_key.clone(),
                    retry_after: 1800,
                    probe_in_flight: false,
                };
                requeue_claimed(cfg, &mut guard, &err).await?;
                if last_error.is_none() {
                    last_error = Some(err);
                }
                continue 'review_dispatch;
            }

            // LLM-provider circuit: same requeue
            // contract as the legacy scopes, but the synthesized
            // error carries the actual admission detail (origin
            // scope_id, retry_after, probe_in_flight) instead of
            // hardcoded constants. After K consecutive failed
            // probes the claim sweeps to NeedsAttention instead
            // of requeueing. Forced-probe
            // marks are deferred until pool admission succeeds so
            // a blocked repo/provider circuit or a saturated pool
            // cannot burn the 2-hour slot.
            let llm_admission = {
                let store = match circuit_store.lock() {
                    Ok(store) => store,
                    Err(_) => {
                        let err = CaduceusError::Other(
                            "circuit mutex poisoned during review admit".into(),
                        );
                        requeue_claimed(cfg, &mut guard, &err).await?;
                        if last_error.is_none() {
                            last_error = Some(err);
                        }
                        continue 'review_dispatch;
                    }
                };
                match &llm_origin {
                    Some(origin) => llm_circuit::admit_deferring_forced_probe_mark(
                        &store,
                        services.clock.as_ref(),
                        origin,
                    )
                    .map(Some),
                    None => Ok(None),
                }
            };
            let llm_admission = match llm_admission {
                Ok(v) => v,
                Err(err) => {
                    requeue_claimed(cfg, &mut guard, &err).await?;
                    if last_error.is_none() {
                        last_error = Some(err);
                    }
                    continue 'review_dispatch;
                }
            };
            let llm_probing = match &llm_admission {
                None => false,
                Some(llm_circuit::LlmAdmission::Go { probing }) => *probing,
                Some(llm_circuit::LlmAdmission::Exhausted {
                    retry_after,
                    consecutive_failures,
                    last_failure_at,
                    opened_at,
                }) => {
                    let origin = llm_origin
                        .as_deref()
                        .expect("LLM Exhausted implies an origin was checked");
                    let err = CaduceusError::CircuitOpen {
                        scope: llm_circuit::LLM_PROVIDER_SCOPE,
                        scope_id: origin.to_string(),
                        retry_after: *retry_after,
                        probe_in_flight: false,
                    };
                    let error_text = err.to_string();
                    crate::runtime::audit::emit_needs_attention(
                        llm_circuit::LLM_PROVIDER_SCOPE,
                        origin,
                        "llm_circuit_exhausted",
                        &crate::scheduler::circuit::ExhaustedEntry {
                            scope: llm_circuit::LLM_PROVIDER_SCOPE.to_string(),
                            scope_id: origin.to_string(),
                            consecutive_failures: *consecutive_failures,
                            last_failure_at: *last_failure_at,
                            opened_at: *opened_at,
                        },
                    );
                    if let Err(finish_err) = guard
                        .finish_needs_attention(
                            &error_text,
                            "llm_circuit_exhausted",
                            "LLM provider unreachable after repeated failed probes; \
                             fix the endpoint or config, then requeue the entry",
                        )
                        .await
                    {
                        requeue_claimed(cfg, &mut guard, &finish_err).await?;
                    }
                    if last_error.is_none() {
                        last_error = Some(err);
                    }
                    continue 'review_dispatch;
                }
                Some(llm_circuit::LlmAdmission::Skip {
                    retry_after,
                    probe_in_flight,
                }) => {
                    let origin = llm_origin
                        .as_deref()
                        .expect("LLM Skip implies an origin was checked");
                    let err = CaduceusError::CircuitOpen {
                        scope: llm_circuit::LLM_PROVIDER_SCOPE,
                        scope_id: origin.to_string(),
                        retry_after: *retry_after,
                        probe_in_flight: *probe_in_flight,
                    };
                    requeue_claimed(cfg, &mut guard, &err).await?;
                    if last_error.is_none() {
                        last_error = Some(err);
                    }
                    continue 'review_dispatch;
                }
            };

            // Admit the entry to the worker pool. Review
            //         claims MUST NOT bypass `pool.admit` — the
            //         shared pool enforces `in_flight <=
            //         worker_parallelism`, at most
            //         `per_repo_parallelism` concurrent targets per
            //         repo, and host-wide per-revision exclusion
            //         via the lease keyed by this exact
            //         `(repo, PR, head_sha)`.
            //         Distinct PRs/revisions of one repo therefore
            //         overlap up to the per-repo cap; the identical
            //         revision is refused (requeued), never run
            //         twice concurrently.
            let lease_key = format!(
                "repo:{}",
                crate::state::review::review_queue_key(&claimed.entry.target)
            );
            let admit = match pool.admit(&lease_key, &repo_key).await {
                Ok(a) => a,
                Err(err) => {
                    // PoolSaturated / DrainTimeout is an
                    // infrastructure failure: requeue with backoff
                    // and continue the drain (mirror of the issue
                    // arm).
                    requeue_claimed(cfg, &mut guard, &err).await?;
                    if last_error.is_none() {
                        last_error = Some(err);
                    }
                    continue 'review_dispatch;
                }
            };

            let mut claimed_repo_probe = None;
            let mut claimed_provider_probe = None;
            let mut claimed_llm_probe = None;
            let probe_claim = {
                let store = match circuit_store.lock() {
                    Ok(store) => store,
                    Err(_) => {
                        drop(admit);
                        let err = CaduceusError::Other(
                            "circuit mutex poisoned during probe claim".into(),
                        );
                        requeue_claimed(cfg, &mut guard, &err).await?;
                        if last_error.is_none() {
                            last_error = Some(err);
                        }
                        continue 'review_dispatch;
                    }
                };
                claim_dispatch_probes(
                    &store,
                    services.clock.as_ref(),
                    &repo_key,
                    repo_probing,
                    provider_probing,
                    llm_probing,
                    llm_origin.as_deref(),
                    &mut claimed_repo_probe,
                    &mut claimed_provider_probe,
                    &mut claimed_llm_probe,
                )
            };
            match probe_claim {
                Ok(true) => {}
                Ok(false) => {
                    release_claimed_probes(
                        &circuit_store,
                        &repo_key,
                        claimed_repo_probe,
                        claimed_provider_probe,
                        claimed_llm_probe,
                        llm_origin.as_deref(),
                    );
                    drop(admit);
                    let err = CaduceusError::CircuitOpen {
                        scope: llm_circuit::LLM_PROVIDER_SCOPE,
                        scope_id: llm_origin.clone().unwrap_or_else(|| repo_key.clone()),
                        retry_after: llm_circuit::PROBE_PENDING_SECONDS,
                        probe_in_flight: true,
                    };
                    requeue_claimed(cfg, &mut guard, &err).await?;
                    if last_error.is_none() {
                        last_error = Some(err);
                    }
                    continue 'review_dispatch;
                }
                Err(err) => {
                    release_claimed_probes(
                        &circuit_store,
                        &repo_key,
                        claimed_repo_probe,
                        claimed_provider_probe,
                        claimed_llm_probe,
                        llm_origin.as_deref(),
                    );
                    drop(admit);
                    requeue_claimed(cfg, &mut guard, &err).await?;
                    if last_error.is_none() {
                        last_error = Some(err);
                    }
                    continue 'review_dispatch;
                }
            }

            // 6.5a.4. Spawn `run_review_claim` into the SAME JoinSet.
            let services_for_task = Arc::clone(&services);
            let store_for_task = Arc::clone(&review_store);
            let client_for_task = Arc::clone(&client);
            let cfg_for_task = cfg.clone();
            let cancellation_for_task = cancellation.clone();
            let resolve_remote_for_task = Arc::clone(&resolve_remote);
            let llm_binding_for_task = llm_origin.as_ref().map(|origin| {
                llm_circuit::LlmProbeBinding::new(
                    Arc::clone(&circuit_store),
                    origin.clone(),
                    claimed_llm_probe,
                )
            });

            set.spawn(async move {
                let mut guard = guard;
                let mut task_http_status: Option<u16> = None;
                let outcome = run_review_claim(
                    cfg_for_task,
                    &services_for_task,
                    client_for_task,
                    store_for_task.as_ref(),
                    claimed,
                    &mut guard,
                    cancellation_for_task,
                    &mut task_http_status,
                    // The Admission RAII guard rides into the task so
                    // the pool permit is held for the worker's full
                    // lifetime (per-task admission contract).
                    admit,
                    resolve_remote_for_task,
                    llm_binding_for_task,
                )
                .await;
                (outcome, task_http_status)
            });

            // 6.5a.5. Same JoinSet cap as the issue arm.
            if set.len() >= worker_parallelism {
                if let Some(joined) = set.join_next().await {
                    fold_joined(
                        joined,
                        &mut http_status,
                        &mut last_error,
                        folded_outcome,
                        "review worker task join error",
                    );
                }
            }
        }

        // 6.5b. Quarantine orphan sweep: the
        //      crash-recovery backstop for per-PR fork-quarantine
        //      clones. A clone whose review queue key
        //      (`owner/repo#pr@head_sha`) is not in any queued or
        //      in-progress review entry is removed with a forensic
        //      `.removed` marker — the guard normally removes clones
        //      at terminal status; this sweep catches clones whose
        //      daemon crashed before the guard ran. Best-effort:
        //      log-and-continue, never aborts the tick.
        let sweep_runner = services.git.clone();
        let _ = sweep_orphan_quarantines(
            state_dir,
            &sweep_runner,
            review_store.review_queue_snapshot(),
        )
        .await;
    }
    Ok((http_status, last_error))
}

fn peek_dispatch_circuits(
    store: &CircuitStore,
    clock: &dyn crate::daemon::orchestration::Clock,
    repo_key: &str,
) -> CaduceusResult<(AdmissionResult, AdmissionResult, bool, bool)> {
    let repo_prior = store.get_record("repository", repo_key)?;
    let provider_prior = store.get_record("provider", "github")?;
    let repo_admit = store.peek_admit("repository", repo_key, clock)?;
    let provider_admit = store.peek_admit("provider", "github", clock)?;
    Ok((
        repo_admit.clone(),
        provider_admit.clone(),
        admission_is_probe(repo_prior.as_ref(), &repo_admit),
        admission_is_probe(provider_prior.as_ref(), &provider_admit),
    ))
}

fn admission_is_probe(
    prior: Option<&crate::scheduler::circuit::CircuitRecord>,
    admit: &AdmissionResult,
) -> bool {
    matches!(admit, AdmissionResult::Admitted)
        && prior.is_some_and(|record| {
            matches!(record.state, CircuitState::Open | CircuitState::HalfOpen)
        })
}

#[allow(clippy::too_many_arguments)]
fn claim_dispatch_probes(
    store: &CircuitStore,
    clock: &dyn crate::daemon::orchestration::Clock,
    repo_key: &str,
    repo_probing: bool,
    provider_probing: bool,
    llm_probing: bool,
    llm_origin: Option<&str>,
    claimed_repo_probe: &mut Option<i64>,
    claimed_provider_probe: &mut Option<i64>,
    claimed_llm_probe: &mut Option<i64>,
) -> CaduceusResult<bool> {
    if repo_probing {
        let claim = store.try_claim_half_open_probe("repository", repo_key, clock)?;
        if !claim.won {
            return Ok(false);
        }
        *claimed_repo_probe = claim.stamped_at;
    }
    if provider_probing {
        let claim = store.try_claim_half_open_probe("provider", "github", clock)?;
        if !claim.won {
            return Ok(false);
        }
        *claimed_provider_probe = claim.stamped_at;
    }
    if let (true, Some(origin)) = (llm_probing, llm_origin) {
        let claim = llm_circuit::claim_probe_slot(store, clock, origin)?;
        if !claim.won {
            return Ok(false);
        }
        *claimed_llm_probe = claim.stamped_at;
    }
    Ok(true)
}

fn release_claimed_probes(
    circuit_store: &Mutex<CircuitStore>,
    repo_key: &str,
    claimed_repo_probe: Option<i64>,
    claimed_provider_probe: Option<i64>,
    claimed_llm_probe: Option<i64>,
    llm_origin: Option<&str>,
) {
    let Ok(store) = circuit_store.lock() else {
        tracing::warn!("circuit mutex poisoned during probe release");
        return;
    };
    if let Some(expected) = claimed_repo_probe {
        if let Err(err) = store.release_probe("repository", repo_key, expected) {
            tracing::warn!(error = %err, "repository probe release failed");
        }
    }
    if let Some(expected) = claimed_provider_probe {
        if let Err(err) = store.release_probe("provider", "github", expected) {
            tracing::warn!(error = %err, "provider probe release failed");
        }
    }
    if let (Some(expected), Some(origin)) = (claimed_llm_probe, llm_origin) {
        if let Err(err) = llm_circuit::release_probe(&store, origin, expected) {
            tracing::warn!(error = %err, "LLM probe release failed");
        }
    }
}

async fn requeue_claimed(
    cfg: &Config,
    guard: &mut ReviewRunGuard,
    err: &CaduceusError,
) -> CaduceusResult<()> {
    let class = classify_error(err);
    if let Err(finish_err) = handle_review_infra_or_retry(cfg.clone(), guard, err, class).await {
        let not_before =
            chrono::Utc::now() + chrono::Duration::seconds(cfg.retry_backoff_seconds as i64);
        if guard
            .finish_infrastructure(&err.to_string(), not_before)
            .await
            .is_err()
        {
            return Err(finish_err);
        }
    }
    Ok(())
}

/// Quarantine orphan sweep over one queue snapshot. A failed
/// snapshot skips the sweep entirely: sweeping against an
/// assumed-empty active set would delete every live fork clone.
/// Best-effort like the tick sweeps — failures log and the tick
/// continues; returns the number of clones removed.
pub(super) async fn sweep_orphan_quarantines(
    state_dir: &Path,
    runner: &crate::worktree::GitRunner,
    snapshot: CaduceusResult<crate::state::review::ReviewQueueState>,
) -> u64 {
    let snapshot = match snapshot {
        Ok(snapshot) => snapshot,
        Err(err) => {
            tracing::warn!(
                error = %err,
                "review quarantine sweep: queue snapshot failed; skipping sweep"
            );
            return 0;
        }
    };
    let active_keys: Vec<String> = snapshot
        .entries
        .values()
        .filter(|entry| entry.phase.is_active())
        .map(|entry| crate::state::review::review_queue_key(&entry.target))
        .collect();
    match crate::repo::fork_quarantine::ForkQuarantine::sweep(state_dir, runner, &active_keys).await
    {
        Ok(removed) => {
            if removed > 0 {
                info!(removed, "fork quarantine sweep removed orphan clones");
            }
            removed
        }
        Err(err) => {
            tracing::warn!(
                error = %err,
                "fork quarantine sweep failed; continuing tick"
            );
            0
        }
    }
}

/// Test seam for [`sweep_orphan_quarantines`]: drives the sweep
/// decision with an injected snapshot result.
#[cfg(feature = "test-seams")]
pub async fn sweep_orphan_quarantines_for_tests(
    state_dir: &Path,
    runner: &crate::worktree::GitRunner,
    snapshot: CaduceusResult<crate::state::review::ReviewQueueState>,
) -> u64 {
    sweep_orphan_quarantines(state_dir, runner, snapshot).await
}
