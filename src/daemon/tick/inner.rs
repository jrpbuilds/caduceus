//! The single tick iteration (`tick_inner`): one whole tick
//! over a caller-owned dispatch JoinSet. The body is a thin
//! sequencer over phases in the `load`, `reap`, `discover`,
//! `dispatch`, and `review_dispatch` submodules, called in the
//! original step order.

mod discover;
mod dispatch;
mod load;
mod reap;
mod review_dispatch;

use std::sync::Arc;

use chrono::{DateTime, Utc};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

use crate::daemon::orchestration::Services;
use crate::daemon::tick::awaiting_review::finish_tick_outcome;
use crate::github::Client;
use crate::infra::config::Config;
use crate::infra::error::{CaduceusError, CaduceusResult};
use crate::scheduler::Pool;
use crate::state::meta::{CadenceGate, MetaStore, TickOutcome};

/// One tick iteration over a caller-owned dispatch JoinSet. With
/// `drain_all`, remaining in-flight tasks are awaited to empty
/// (one-shot semantics). Without it, only already-finished tasks
/// are folded in (`try_join_next`) and still-running tasks carry
/// over to the next iteration, so admissions and dispatches keep
/// flowing while earlier reviews run — bounded by the same pool
/// permits and per-repo cap. `first_iteration` is set only on
/// the first iteration of a long-lived process: the disk sampler
/// spawns and OCI startup recovery (step 3.1) runs only then.
/// Reconciling on later iterations would tear down containers
/// belonging to runs the retained JoinSet is still supervising
/// (their rows read non-terminal until the cohort settles), so
/// startup recovery is strictly once per process.
#[allow(clippy::too_many_arguments)]
pub async fn tick_inner(
    mut cfg: Config,
    services: Services,
    pool: Arc<Pool>,
    cancellation: CancellationToken,
    set: &mut JoinSet<(CaduceusResult<TickOutcome>, Option<u16>)>,
    drain_all: bool,
    first_iteration: bool,
) -> CaduceusResult<TickOutcome> {
    let state_dir = cfg.state_dir.clone();

    load::bootstrap(&mut cfg, &services, &cancellation, first_iteration).await?;

    let (meta, gate, now, use_sqlite, store) = match load::load_state(
        &cfg,
        &services,
        &state_dir,
        &cancellation,
        first_iteration,
    )
    .await?
    {
        load::LoadOutcome::Done(outcome) => return Ok(outcome),
        load::LoadOutcome::Ready(loaded) => {
            let load::LoadedState {
                meta,
                gate,
                now,
                use_sqlite,
                store,
            } = *loaded;
            (meta, gate, now, use_sqlite, store)
        }
    };

    reap::reap(&cfg, &services, &state_dir, use_sqlite).await;

    let circuit_store =
        reap::open_circuit_and_poll_awaiting(&cfg, &services, &state_dir, &store).await?;

    let (client, repos, any_304, any_200) =
        match discover::discover_and_poll(&cfg, &services, &gate, &meta, now, &store).await? {
            discover::DiscoverOutcome::Done(outcome) => return Ok(outcome),
            discover::DiscoverOutcome::Ready {
                client,
                repos,
                any_304,
                any_200,
            } => (client, repos, any_304, any_200),
        };

    let (pr_step_error, review_store) = discover::review_discovery_and_finalize(
        &cfg,
        &services,
        &state_dir,
        client,
        &repos,
        &circuit_store,
        use_sqlite,
        cancellation.clone(),
    )
    .await;

    // 6. Drain the queue into a bounded `JoinSet` dispatch loop.
    //
    // Each iteration: (a) `acquire_next` under `LeaderToken::with_lock`
    // (existing API, no change); (b) the circuit-breaker probe inlined
    // from the synchronous version (preserves NeedsAttention routing);
    // (c) `pool.admit(&repo_key)` — a lazy, per-iteration acquire that
    // keeps `in_flight <= worker_parallelism`; (d) `run_claim` is
    // spawned into a `JoinSet` that owns its own `_admit: Admission`
    // (RAII on drop), preserving the per-task admission lifetime
    // contract /; (e) when the JoinSet reaches
    // `worker_parallelism`, `join_next` is awaited and the result is
    // folded into the outer `http_status` / `last_error`. The loop
    // drains until `acquire_next` returns `None`; a final drain loop
    // ensures no spawned task is orphaned.
    //
    // `services` and `meta` are wrapped in `Arc` so the spawned
    // closures can hold their own `'static` references; `store` and
    // `client` were already `Arc`-backed. Each spawned task gets its
    // own `Option<u16>` http-status slot, returned alongside the
    // `CaduceusResult<TickOutcome>` so the dispatch loop can fold
    // any non-`None` value into the outer `http_status`.
    let services = Arc::new(services);
    let meta = Arc::new(meta);
    let client: Arc<Client> = Arc::clone(services.github.inner());

    let (http_status, last_error, worker_parallelism) = dispatch::dispatch_issues(
        &cfg,
        Arc::clone(&services),
        Arc::clone(&meta),
        Arc::clone(&pool),
        cancellation.clone(),
        Arc::clone(&client),
        Arc::clone(&store),
        Arc::clone(&circuit_store),
        &state_dir,
        set,
        pr_step_error,
    )
    .await?;

    let (http_status, last_error) = review_dispatch::dispatch_reviews(
        &cfg,
        Arc::clone(&services),
        Arc::clone(&pool),
        cancellation,
        Arc::clone(&client),
        Arc::clone(&circuit_store),
        &state_dir,
        set,
        review_store,
        http_status,
        last_error,
        worker_parallelism,
    )
    .await?;

    let (http_status, last_error) =
        dispatch::fold_finished(set, drain_all, http_status, last_error).await;

    persist(
        &gate,
        meta.as_ref(),
        now,
        any_304,
        any_200,
        http_status,
        cfg.poll_interval_seconds,
        last_error.as_ref(),
    )
}

#[allow(clippy::too_many_arguments)]
fn persist(
    gate: &CadenceGate,
    meta: &MetaStore,
    now: DateTime<Utc>,
    any_304: bool,
    any_200: bool,
    http_status: Option<u16>,
    poll_interval_seconds: u64,
    last_error: Option<&CaduceusError>,
) -> CaduceusResult<TickOutcome> {
    // 7. Persist the final tick outcome. With the queue
    //    drained, the tick reports `Idle304` if every polled
    //    repo returned a cached 304, otherwise `IdleEmpty`.
    let outcome = if any_304 && !any_200 {
        TickOutcome::Idle304
    } else {
        TickOutcome::IdleEmpty
    };
    finish_tick_outcome(
        gate,
        meta,
        now,
        outcome,
        http_status,
        poll_interval_seconds,
        last_error,
    )?;
    Ok(outcome)
}
