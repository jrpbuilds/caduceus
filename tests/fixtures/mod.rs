//! Reusable test fixtures shared across the v1.0 integration
//! tests.
//!
//! Every file under `tests/fixtures/` is a plain Rust source
//! file (not a test binary — Cargo does not auto-discover
//! subdirectories of `tests/`). Consumers wire the fixture in
//! by adding, near the top of their `tests/<name>_test.rs`:
//!
//! ```ignore
//! #[path = "fixtures/mod.rs"]
//! mod fixtures;
//! ```
//!
//! The fixture is gated to dev-only code paths because every
//! module pulls in `wiremock`, `tempfile`, and `tokio` and none
//! of those should leak into the production binary.
//!
//! Module-level `dead_code` policy (#623 item-3 decision,
//! 2026-12-18): fixture files are a shared toolbox compiled
//! into every including test binary via `#[path]`, so an item
//! being unused in one binary is normal, not dead by default.
//! Whole-module `#![allow(dead_code)]` is therefore retained
//! per file, with the rationale recorded alongside it. The
//! zero-reference items were audited individually in the #623
//! item-3 slice; narrow per-item allows were rejected as
//! churn without signal.

#[cfg(test)]
mod canonical;
#[cfg(test)]
mod crash_point;
#[cfg(test)]
mod doctor_report;
#[cfg(test)]
mod fake_clock;
#[cfg(test)]
mod fake_llm;
#[cfg(test)]
mod git_daemon;
#[cfg(test)]
mod git_origin;
#[cfg(test)]
mod github;
#[cfg(test)]
mod process_tree;
#[cfg(test)]
mod release_binary;
#[cfg(test)]
mod script;
#[cfg(test)]
mod tempdir;

#[cfg(test)]
mod app_key;
#[cfg(test)]
#[allow(unused_imports)]
pub use app_key::test_private_key_pem;
#[cfg(test)]
#[allow(unused_imports)]
pub use canonical::{canonical_bytes, canonical_cases_bytes, sha256_hex, CanonError};
#[cfg(test)]
#[allow(unused_imports)]
pub use crash_point::CrashPoint;
#[cfg(test)]
#[allow(unused_imports)]
pub use doctor_report::{classify_doctor, DoctorVerdict};
#[cfg(test)]
#[allow(unused_imports)]
pub use fake_clock::FakeClock;
#[cfg(test)]
#[allow(unused_imports)]
pub use fake_llm::{refusal_response, tool_response, FakeClient, FakeStep};
#[cfg(test)]
#[allow(unused_imports)]
pub use git_daemon::{
    clone_main, free_port_127, git_in, init_bare_with_empty_main, reap_stale_git_daemons,
    run_with_timeout, wait_for_port_127, GitDaemon, ReapSummary,
};
#[cfg(test)]
#[allow(unused_imports)]
pub use git_origin::LocalOrigin;
#[cfg(test)]
#[allow(unused_imports)]
pub use github::{Counts, MockGitHub};
#[cfg(test)]
#[allow(unused_imports)]
pub use process_tree::{assert_no_survivors, snapshot_subtree, ProcessTree};
#[cfg(test)]
#[allow(unused_imports)]
pub use release_binary::{ReleaseBinary, RunSupervisorArgs};
#[cfg(test)]
#[allow(unused_imports)]
pub use script::write_executable_script;
#[cfg(test)]
#[allow(unused_imports)]
pub use tempdir::{
    cleanup_tempdir_path, sweep_stale_tempdirs, sweep_stale_tempdirs_forced, tempdir, tempdir_owned,
};
