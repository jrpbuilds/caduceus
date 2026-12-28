//! Durability surface — every persistent backend the daemon touches.
//!
//! Owns the JSON metadata file, the JSON → SQLite migrator, the
//! SQLite state store, and backup retention that bridges both
//! file formats. (The issue queue store is gone;
//! `state.json`/`claims/` fossils are ignored.)
//!
//! Module shape:
//!
//! - [`daemon_lock`] — `daemon.lock` (reap/GC/vacuum) and `publish.lock` flocks.
//! - [`identity`] — portable process-identity helpers for claims.
//! - [`meta`] — `MetaStore`, `CadenceGate`, and the rate-limit observer.
//! - [`store`] — the v1.0 SQLite store.
//! - [`migrate_to_sqlite`] — `caduceus migrate-state --to-sqlite`.
//! - [`retention`] — backup, corruption-archive, finished-run
//!   artifact, and terminal OCI run-dir pruning, driven by
//!   `run_retention_days` on the tick cadence.

pub mod daemon_lock;
pub mod identity;
pub mod meta;
pub mod migrate_to_sqlite;
pub mod oci_run;
pub mod retention;
pub mod review;
pub mod store;

// The daemon lock is reached through the crate root
// (`caduceus::DaemonLock`) by the CLI and the lock helper binary.
pub use daemon_lock::{DaemonLock, LoopLock, PublishLock};

// Explicit re-exports of the review stores' canonical surface.
pub use crate::state::review::{
    parse_review_history, parse_review_queue_state, parse_review_state_map, review_claim_digest,
    review_queue_key, review_state_key, serialize_review_history, serialize_review_queue_state,
    serialize_review_state_map, ClaimedReview, ReviewClaimToken, ReviewEnqueueOutcome,
    ReviewHistoryFile, ReviewHistoryRow, ReviewPhase, ReviewQueueEntry, ReviewQueueState,
    ReviewStateMap, ReviewStore,
};
