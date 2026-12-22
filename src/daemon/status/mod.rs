//! `caduceus status` reporter. Reads queue + metadata + heartbeats
//! through the normal resolution chain.
//!
//! The reporter is the orchestrator's only observability surface
//! for live workers; the file format is the JSON envelope the
//! supervisor writes (see [`crate::worker::supervisor::Heartbeat`]).
//!
//! Human output has golden fixtures matching the README; the
//! JSON output carries a schema-version field. Missing state
//! is reported as a distinct nonzero diagnostic; corrupt
//! state is reported as a separate nonzero diagnostic that
//! preserves the underlying file.

pub mod build;
pub mod collect;
pub mod render;
pub mod render_interactive;
pub mod render_plain;
pub mod types;

pub use self::build::{build_report, build_report_from_state, build_report_with_worker_arg};
pub use self::collect::compute_next_head;
pub use self::render::{render_human, render_human_styled, render_json, report};
pub use self::types::{
    BlockedEntry, DoctorStatus, LiveWorker, StatusDiagnostic, StatusReport,
    HEARTBEAT_STALE_SECONDS, STATUS_SCHEMA_VERSION,
};
