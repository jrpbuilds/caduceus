//! Executor domain harness: OCI sandbox spec, policy, lifecycle,
//! credential-leak, and identity tests consolidated into one binary.

#[allow(dead_code)]
#[path = "fixtures/mod.rs"]
mod fixtures;
#[allow(dead_code)]
#[path = "executor/support/mod.rs"]
mod support;

#[path = "executor/credential_leak_test.rs"]
mod credential_leak_test;
#[path = "executor/executor_config_test.rs"]
mod executor_config_test;
#[path = "executor/executor_oci_test.rs"]
mod executor_oci_test;
#[path = "executor/identity_resolution_test.rs"]
mod identity_resolution_test;
#[path = "executor/network_isolation_test.rs"]
mod network_isolation_test;
#[path = "executor/oci_args_test.rs"]
mod oci_args_test;
#[path = "executor/oci_engine_seam_test.rs"]
mod oci_engine_seam_test;
#[path = "executor/oci_ensure_image_test.rs"]
mod oci_ensure_image_test;
#[path = "executor/oci_env_file_test.rs"]
mod oci_env_file_test;
#[path = "executor/oci_image_inspect_test.rs"]
mod oci_image_inspect_test;
#[path = "executor/oci_image_policy_test.rs"]
mod oci_image_policy_test;
#[path = "executor/oci_image_verify_test.rs"]
mod oci_image_verify_test;
#[path = "executor/oci_label_test.rs"]
mod oci_label_test;
#[path = "executor/oci_lifecycle_stub_test.rs"]
mod oci_lifecycle_stub_test;
#[path = "executor/oci_lifecycle_test.rs"]
mod oci_lifecycle_test;
#[path = "executor/oci_provenance_test.rs"]
mod oci_provenance_test;
#[path = "executor/oci_run_dir_cleanup_test.rs"]
mod oci_run_dir_cleanup_test;
#[path = "executor/policy_test.rs"]
mod policy_test;
#[path = "executor/resource_limit_test.rs"]
mod resource_limit_test;
#[path = "executor/review_sandbox_test.rs"]
mod review_sandbox_test;
#[path = "executor/sandbox_binary_worker_test.rs"]
mod sandbox_binary_worker_test;
#[path = "executor/sandbox_renderer_test.rs"]
mod sandbox_renderer_test;
#[path = "executor/sandbox_resolve_test.rs"]
mod sandbox_resolve_test;
#[path = "executor/sandbox_spec_env_test.rs"]
mod sandbox_spec_env_test;
#[path = "executor/tamper_test.rs"]
mod tamper_test;
#[path = "executor/work_target_test.rs"]
mod work_target_test;
