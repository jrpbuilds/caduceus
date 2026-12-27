//! Tick phase: the fold of finished in-flight tasks.
//! In-flight issue entries are ignored (the issue queue
//! is dead), and the review-claim drain lives in
//! `review_dispatch`.

use tokio::task::JoinSet;

use crate::daemon::tick::run::fold_joined;
use crate::infra::error::{CaduceusError, CaduceusResult};
use crate::state::meta::TickOutcome;

pub(super) async fn fold_finished(
    set: &mut JoinSet<(CaduceusResult<TickOutcome>, Option<u16>)>,
    drain_all: bool,
    mut http_status: Option<u16>,
    mut last_error: Option<CaduceusError>,
    folded_outcome: &mut TickOutcome,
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
                folded_outcome,
                "worker task join error",
            );
        }
    } else {
        while let Some(joined) = set.try_join_next() {
            fold_joined(
                joined,
                &mut http_status,
                &mut last_error,
                folded_outcome,
                "worker task join error",
            );
        }
    }
    (http_status, last_error)
}
