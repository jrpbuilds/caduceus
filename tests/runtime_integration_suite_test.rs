//! OS-portability harness: runtime syscalls, lifecycle integration,
//! architecture contracts, and promoted infra tests in one binary.

#[allow(dead_code)]
#[path = "review/event_capture.rs"]
mod event_capture;
#[allow(dead_code)]
#[path = "fixtures/mod.rs"]
mod fixtures;
#[path = "review/lifecycle_harness.rs"]
mod harness;

pub use harness::{git_remote, review_support};

#[path = "daemon/daemon_lock_test.rs"]
mod daemon_lock_test;
#[path = "infra/disk_test.rs"]
mod disk_test;
#[path = "architecture/docs_contract_test.rs"]
mod docs_contract_test;
#[path = "integration/fork_review_lifecycle_test.rs"]
mod fork_review_lifecycle_test;
#[path = "infra/install_test.rs"]
mod install_test;
#[path = "integration/integration_test.rs"]
mod integration_test;
#[path = "architecture/oci_annotation_contract_test.rs"]
mod oci_annotation_contract_test;
#[path = "architecture/oci_fixture_parity_test.rs"]
mod oci_fixture_parity_test;
#[path = "architecture/oci_independence_test.rs"]
mod oci_independence_test;
#[path = "runtime/open_no_follow_test.rs"]
mod open_no_follow_test;
#[path = "worker/process_identity_test.rs"]
mod process_identity_test;
#[path = "runtime/review_event_catalog_test.rs"]
mod review_event_catalog_test;
#[path = "runtime/review_rerun_step_test.rs"]
mod review_rerun_step_test;
#[path = "runtime/review_rerun_test.rs"]
mod review_rerun_test;
#[path = "daemon/signal_test.rs"]
mod signal_test;
