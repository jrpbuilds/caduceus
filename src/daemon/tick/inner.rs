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

#[cfg(feature = "test-seams")]
pub use review_dispatch::sweep_orphan_quarantines_for_tests;

use std::sync::Arc;

use chrono::{DateTime, Utc};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

use crate::daemon::orchestration::Services;
use crate::daemon::tick::awaiting_review::{
    extract_http_status, finish_tick_outcome, outcome_for_fold,
};
use crate::github::Client;
use crate::infra::config::Config;
use crate::infra::error::{CaduceusError, CaduceusResult};
use crate::scheduler::Pool;
use crate::state::meta::{CadenceGate, MetaStore, TickOutcome};

fn is_rate_limited(err: &CaduceusError) -> bool {
    matches!(err.source_error(), CaduceusError::RateLimited { .. })
}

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
    services.github.clear_last_rate_limit();

    load::bootstrap(&mut cfg, &services, &cancellation, first_iteration).await?;

    // `_tick_leader` binds at fn scope so the scheduler lock is
    // held until this tick returns; binding it inside the match
    // arm would drop leadership before the first phase runs.
    let load::LoadedState {
        meta,
        gate,
        now,
        use_sqlite,
        tick_leader: _tick_leader,
    } = match load::load_state(&cfg, &services, &state_dir, &cancellation, first_iteration).await? {
        load::LoadOutcome::Done(outcome) => return Ok(outcome),
        load::LoadOutcome::Ready(loaded) => *loaded,
    };

    reap::reap(&cfg, &services, &state_dir, use_sqlite).await;

    let circuit_store = reap::open_circuit_store(&cfg, &state_dir).await?;

    let (client, repos) =
        match discover::discover_and_poll(&cfg, &services, &gate, &meta, now).await? {
            discover::DiscoverOutcome::Done(outcome) => return Ok(outcome),
            discover::DiscoverOutcome::Ready { client, repos } => (client, repos),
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

    // 6. The only claim drain left is the review dispatch
    //    below: in-flight issue entries are ignored entirely.
    //    The PR step's error still seeds the fold slots so a
    //    step-level failure is persisted by the tick-finish
    //    paths.
    let services = Arc::new(services);
    let meta = Arc::new(meta);
    let client: Arc<Client> = Arc::clone(&services.github);

    let http_status: Option<u16> = pr_step_error.as_ref().and_then(extract_http_status);
    let last_error: Option<CaduceusError> = pr_step_error;
    let worker_parallelism = cfg.worker_parallelism.max(1) as usize;

    let mut folded_outcome = TickOutcome::IdleEmpty;
    let (http_status, last_error) = if last_error.as_ref().is_some_and(is_rate_limited) {
        (http_status, last_error)
    } else {
        review_dispatch::dispatch_reviews(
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
            &mut folded_outcome,
        )
        .await?
    };

    let (http_status, last_error) =
        dispatch::fold_finished(set, drain_all, http_status, last_error, &mut folded_outcome).await;

    persist(
        &gate,
        meta.as_ref(),
        now,
        http_status,
        cfg.poll_interval_seconds,
        last_error.as_ref(),
        folded_outcome,
        client.last_rate_limit().as_ref(),
    )
}

#[allow(clippy::too_many_arguments)] // tick persist + success-path rate-limit observation
fn persist(
    gate: &CadenceGate,
    meta: &MetaStore,
    now: DateTime<Utc>,
    http_status: Option<u16>,
    poll_interval_seconds: u64,
    last_error: Option<&CaduceusError>,
    folded_outcome: TickOutcome,
    success_observation: Option<&crate::github::RateLimitInfo>,
) -> CaduceusResult<TickOutcome> {
    // 7. Persist the final tick outcome. A tick with nothing
    //    to fold reports IdleEmpty; folded worker results
    //    (`Processed`/`Failed`/`Cancelled`/`RateLimited`)
    //    survive so one-shot exits reflect review work.
    let outcome = outcome_for_fold(folded_outcome, last_error);
    finish_tick_outcome(
        gate,
        meta,
        now,
        outcome,
        http_status,
        poll_interval_seconds,
        last_error,
        success_observation,
    )?;
    Ok(outcome)
}
