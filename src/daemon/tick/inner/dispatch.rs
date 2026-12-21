//! Tick phase: the issue-claim dispatch loop (step 6) and the
//! fold of finished in-flight tasks (step 6.6). Extracted
//! mechanically from `tick_inner`; `?` propagation and the
//! JoinSet cap discipline are unchanged.

use std::path::Path;
use std::sync::{Arc, Mutex};

use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use ulid::Ulid;

use crate::daemon::orchestration::{classify_error, ActiveRunGuard, Services};
use crate::daemon::tick::awaiting_review::{extract_http_status, handle_infra_or_retry};
use crate::daemon::tick::per_claim::run_claim;
use crate::daemon::tick::run::fold_joined;
use crate::github::Client;
use crate::infra::config::Config;
use crate::infra::error::{CaduceusError, CaduceusResult};
use crate::scheduler::circuit::{AdmissionResult, CircuitStore};
use crate::scheduler::{LeaderToken, Pool};
use crate::state::meta::{MetaStore, TickOutcome};
use crate::state::queue::StateStore;

#[allow(clippy::too_many_arguments)]
pub(super) async fn dispatch_issues(
    cfg: &Config,
    services: Arc<Services>,
    meta: Arc<MetaStore>,
    pool: Arc<Pool>,
    cancellation: CancellationToken,
    client: Arc<Client>,
    store: Arc<StateStore>,
    circuit_store: Arc<Mutex<CircuitStore>>,
    state_dir: &Path,
    set: &mut JoinSet<(CaduceusResult<TickOutcome>, Option<u16>)>,
    pr_step_error: Option<CaduceusError>,
) -> CaduceusResult<(Option<u16>, Option<CaduceusError>, usize)> {
    // The PR step's error (if any) seeds the drain's error slots so a
    // step-level failure is persisted by the tick-finish paths (D14)
    // while the drain itself still runs (AC3).
    let mut http_status: Option<u16> = pr_step_error.as_ref().and_then(extract_http_status);
    let mut last_error: Option<CaduceusError> = pr_step_error;
    let worker_parallelism = cfg.worker_parallelism.max(1) as usize;
    // Per-tick claim cap: bounds how many queue entries
    // one tick will claim before returning. 0 == unbounded (the
    // earlier drain-the-queue behavior). The cap only stops claiming
    // new entries; the JoinSet drain below still runs to completion.
    let max_issues_per_tick = cfg.max_issues_per_tick;
    let mut processed: u32 = 0;

    'dispatch: loop {
        // Per-tick claim cap: check before acquiring the next entry
        // so exactly `max_issues_per_tick` claims happen per tick.
        if max_issues_per_tick != 0 && processed >= max_issues_per_tick {
            break 'dispatch;
        }
        // 6.1. Acquire the next eligible entry under the
        //      scheduler lock. Existing API, preserved exactly.
        let run_id_candidate = Ulid::generate().to_string();
        let store_clone = Arc::clone(&store);
        let clock_now = services.clock.now();
        let claimed = match LeaderToken::with_lock(state_dir, || {
            store_clone.acquire_next(&run_id_candidate, std::process::id(), clock_now)
        })? {
            Some(c) => c,
            None => break 'dispatch,
        };
        // Count the claim immediately: circuit-blocked and
        // pool-saturated entries are requeued via `continue 'dispatch`
        // below, but they still consume quota so a flood of blocked
        // entries cannot starve real work.
        processed += 1;

        // 6.2. Circuit-breaker probe (inlined from the prior
        //      synchronous path). On a circuit-blocked repo or
        //      provider, requeue the entry and continue the
        //      drain; the spec's "partial cancellation releases
        //      guards" scenario demands the tick continue past
        //      a single blocked entry.
        let repo_key = format!("{}/{}", claimed.entry.key.owner, claimed.entry.key.repo);
        let (repo_admit, provider_admit) = {
            let store = circuit_store.lock().map_err(|_| {
                CaduceusError::Other("circuit mutex poisoned during issue admit".into())
            })?;
            (
                store.try_admit("repository", &repo_key, services.clock.as_ref())?,
                store.try_admit("provider", "github", services.clock.as_ref())?,
            )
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
            let log_path = state_dir.join("processor.log");
            let mut guard = ActiveRunGuard::new(
                claimed.claim.clone(),
                Arc::clone(&store),
                log_path,
                claimed.entry.key.clone(),
            );
            let err = CaduceusError::CircuitOpen {
                scope: "repository",
                scope_id: repo_key.clone(),
                retry_after: 1800,
                probe_in_flight: false,
            };
            let class = classify_error(&err);
            let outcome = handle_infra_or_retry(cfg.clone(), &mut guard, &err, class).await?;
            let _ = outcome;
            if last_error.is_none() {
                last_error = Some(err);
            }
            continue 'dispatch;
        }

        // 6.3. Admit the entry to the worker pool. The pool's
        //      lazy, per-iteration acquire ensures
        //      `in_flight <= worker_parallelism` whenever the
        //      dispatch loop pulls a new claim. The lease key is
        //      per target (this issue), so distinct issues of one
        //      repo may overlap up to `per_repo_parallelism`; the
        //      lease store wired into the pool at construction
        //      promotes per-target exclusion from process-local to
        //      host-wide (/ SCHED-001).
        let lease_key = format!("repo:{}", claimed.entry.key.display_key());
        let admit = match pool.admit(&lease_key, &repo_key).await {
            Ok(a) => a,
            Err(err) => {
                // PoolSaturated / DrainTimeout is an
                // infrastructure failure: requeue with backoff
                // via the existing path and continue the drain.
                let log_path = state_dir.join("processor.log");
                let mut guard = ActiveRunGuard::new(
                    claimed.claim.clone(),
                    Arc::clone(&store),
                    log_path,
                    claimed.entry.key.clone(),
                );
                let class = classify_error(&err);
                let outcome = handle_infra_or_retry(cfg.clone(), &mut guard, &err, class).await?;
                let _ = outcome;
                if last_error.is_none() {
                    last_error = Some(err);
                }
                continue 'dispatch;
            }
        };

        // 6.4. Spawn `run_claim` into the JoinSet. The closure
        //      owns its own `Admission` (RAII on drop), an owned
        //      `ActiveRunGuard`, and an owned per-task
        //      `http_status` slot. The outer slot is folded on
        //      each `join_next` completion.
        let log_path = state_dir.join("processor.log");
        let guard = ActiveRunGuard::new(
            claimed.claim.clone(),
            Arc::clone(&store),
            log_path,
            claimed.entry.key.clone(),
        );
        let services_for_task = Arc::clone(&services);
        let pool_for_task = Arc::clone(&pool);
        let store_for_task = Arc::clone(&store);
        let meta_for_task = Arc::clone(&meta);
        let client_for_task = Arc::clone(&client);
        let cfg_for_task = cfg.clone();
        let cancellation_for_task = cancellation.clone();

        set.spawn(async move {
            let mut guard = guard;
            let mut task_http_status: Option<u16> = None;
            let outcome = run_claim(
                cfg_for_task,
                &services_for_task,
                pool_for_task,
                admit,
                store_for_task.as_ref(),
                &meta_for_task,
                client_for_task,
                claimed,
                &mut guard,
                cancellation_for_task,
                &mut task_http_status,
            )
            .await;
            (outcome, task_http_status)
        });

        // 6.5. When the JoinSet is at the cap, await one
        //      completion before pulling the next claim. This
        //      enforces `in_flight < worker_parallelism - 1`
        //      before each new acquire (Req 2 — lazy acquire
        //      maintains invariant).
        if set.len() >= worker_parallelism {
            if let Some(joined) = set.join_next().await {
                fold_joined(
                    joined,
                    &mut http_status,
                    &mut last_error,
                    "worker task join error",
                );
            }
        }
    }
    Ok((http_status, last_error, worker_parallelism))
}

pub(super) async fn fold_finished(
    set: &mut JoinSet<(CaduceusResult<TickOutcome>, Option<u16>)>,
    drain_all: bool,
    mut http_status: Option<u16>,
    mut last_error: Option<CaduceusError>,
) -> (Option<u16>, Option<CaduceusError>) {
    // 6.6. Fold any finished in-flight tasks. In drain-all mode
    //      (one-shot tick) this awaits the JoinSet to empty; in
    //      loop mode only already-finished tasks are folded and
    //      the rest carry over to the next iteration. Every
    //      per-task http_status gets folded into the outer slot,
    //      every per-task error is captured in `last_error`.
    if drain_all {
        while let Some(joined) = set.join_next().await {
            fold_joined(
                joined,
                &mut http_status,
                &mut last_error,
                "worker task join error",
            );
        }
    } else {
        while let Some(joined) = set.try_join_next() {
            fold_joined(
                joined,
                &mut http_status,
                &mut last_error,
                "worker task join error",
            );
        }
    }
    (http_status, last_error)
}
