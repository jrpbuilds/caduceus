//! Worker contract — the worker-result contract, context builders,
//! and prompt templates.
//!
//! The trusted-host supervisor subsystem was deleted in P6-4; the
//! OCI executor is the sole dispatch path. This module keeps the
//! target-neutral contract surface (result parsing, env deny
//! authority, heartbeat envelope) that the daemon and the OCI
//! executor share.

pub mod context;
pub mod heartbeat;
pub mod prompt;
pub mod review_prompt;
pub mod worker_contract;

// Re-export the canonical worker-contract surface at `crate::worker::*`
// so callers that reach for `WorkerResult`, `parse_result_file`,
// etc. resolve the same way.
pub use crate::worker::worker_contract::{
    parse_result_file, parse_review_result_file, truncate_pull_request_title,
    validate_worker_result, WorkerResult, WorkerStatus, MAX_ARTIFACTS, MAX_ARTIFACT_KEY_LEN,
    MAX_PULL_REQUEST_TITLE_CHARS, MAX_RESULT_FILE_BYTES, MAX_REVIEW_RESULT_FILE_BYTES,
    MAX_SUMMARY_BYTES,
};

// Test seam: re-export the body-truncation helper so integration
// tests can assert the truncation contract without owning a runtime.
pub use self::context::truncate_body_for_tests;
