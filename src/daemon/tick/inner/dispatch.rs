//! Tick phase: the fold of finished in-flight tasks (step 6.6).
//! Extracted mechanically from `tick_inner`.
//!
//! The step-6 issue-claim dispatch loop was deleted in
//! P6-2 (#956) with the ticket path: in-flight issue
//! entries are terminally dispositioned in the reap phase, and
//! the review-claim drain lives in `review_dispatch`.

use tokio::task::JoinSet;

use crate::daemon::tick::run::fold_joined;
use crate::infra::error::{CaduceusError, CaduceusResult};
use crate::state::meta::TickOutcome;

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
