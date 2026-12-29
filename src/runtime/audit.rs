//! Circuit breaker audit events and the review event catalog.

use tracing::{info, warn};

use crate::daemon::orchestration::Clock;
use crate::scheduler::circuit::{CircuitState, ExhaustedEntry};

/// Record a circuit state transition.
///
/// Emits a `tracing::info!` event with scope, scope_id, the
/// transition path, and the current timestamp.
pub fn record_circuit_transition(
    scope: &str,
    scope_id: &str,
    from: &CircuitState,
    to: &CircuitState,
    clock: &dyn Clock,
) {
    info!(
        circuit.scope = %scope,
        circuit.scope_id = %scope_id,
        circuit.from = %from,
        circuit.to = %to,
        circuit.timestamp = clock.now_unix(),
        "circuit state transition"
    );
}

/// Emit a NeedsAttention event for a circuit that has been open
/// longer than the max degraded age.
pub fn emit_needs_attention(scope: &str, scope_id: &str, reason: &str, entry: &ExhaustedEntry) {
    warn!(
        circuit.scope = %scope,
        circuit.scope_id = %scope_id,
        circuit.reason = %reason,
        circuit.consecutive_failures = entry.consecutive_failures,
        circuit.last_failure_at = entry.last_failure_at,
        circuit.opened_at = entry.opened_at,
        "circuit needs attention: circuit has been open beyond max degraded age"
    );
}

/// Review event catalog.
///
/// One seam that re-exports every structured review event name from
/// its producing site, so the CLI, docs, and the catalog test
/// (`tests/runtime/review_event_catalog_test.rs`) can enumerate the
/// stable operator-facing names without depending on the producing
/// module layout. The constants are the producing sites' own `pub
/// const …: &str` values — this module adds no new names and no
/// emit logic. Names are asserted against the literals by the
/// catalog test; `review_failed_verdict` and
/// `review_execution_failed` are deliberately distinct strings and
/// never conflated.
///
/// Out of catalog: `review_skipped_pr_closed_unmerged`
/// (`crate::review::finalize::EVENT_SKIPPED_PR_CLOSED_UNMERGED`) is a
/// event kept for the finalizer's quiet skip; it is intentionally
/// not listed here.
pub mod review_events {
    pub use crate::daemon::tick::per_review::{
        REVIEW_CANCELLED_PR_MERGED_EVENT, REVIEW_EXECUTION_FAILED_EVENT,
        REVIEW_FAILED_VERDICT_EVENT, REVIEW_PASSED_EVENT, REVIEW_RETRY_SCHEDULED_EVENT,
        REVIEW_SKIPPED_HEAD_SHA_UNAVAILABLE_EVENT, REVIEW_SKIPPED_PR_GONE_EVENT,
        REVIEW_STARTED_EVENT, REVIEW_WORKER_COMPLETED_EVENT,
    };
    pub use crate::daemon::tick::review_discovery::{
        ADMITTED_EVENT, DISCOVERED_EVENT, SKIPPED_ALREADY_COMPLETE_EVENT, SKIPPED_CI_FAILED_EVENT,
        SKIPPED_DRAFT_EVENT, STALE_SHA_EVENT,
    };
    pub use crate::daemon::tick::review_rerun::{
        RERUN_REQUESTED_EVENT, RERUN_SKIPPED_BOT_EVENT, RERUN_SKIPPED_IN_PROGRESS_EVENT,
        RERUN_SKIPPED_UNTRUSTED_EVENT,
    };
    pub use crate::github::fork_gate::FORK_SKIP_EVENT;
    pub use crate::repo::review_integrity::MUTATION_VIOLATION_EVENT;
    pub use crate::review::finalize::{
        EVENT_PUBLISHED, EVENT_PUBLISH_FAILED_RETRYABLE, EVENT_PUBLISH_STARTED,
        EVENT_SKIPPED_PR_MERGED, EVENT_SUPPRESSED_STALE_GENERATION,
    };
    pub use crate::worker::review_prompt::OVERSIZED_PR_EVENT;
}
