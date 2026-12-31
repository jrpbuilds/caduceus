//! `caduceus status` reporter. Reads metadata + heartbeats
//! through the normal resolution chain.
//!
//! The reporter is the orchestrator's only observability surface
//! for live workers; the file format is the JSON envelope the
//! supervisor writes (see [`crate::worker::heartbeat::Heartbeat`]).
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

pub use self::build::{build_report, build_report_from_state};
pub use self::render::{
    render_human, render_human_styled, render_human_with_caps, render_json, report,
    report_with_caps,
};
pub use self::types::{
    DoctorStatus, LiveWorker, StatusDiagnostic, StatusReport, HEARTBEAT_STALE_SECONDS,
    STATUS_SCHEMA_VERSION,
};
