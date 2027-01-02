//! LLM client and worker domain harness: chat wire contract,
//! capabilities, probe, and worker-result tests in one binary.

#[allow(dead_code)]
#[path = "fixtures/mod.rs"]
mod fixtures;
#[allow(dead_code)]
#[path = "fixtures/git_remote.rs"]
mod git_remote;
#[allow(dead_code)]
#[path = "fixtures/review_support.rs"]
mod review_support;

#[path = "llm/capabilities_test.rs"]
mod capabilities_test;
#[path = "llm/chat_client_test.rs"]
mod chat_client_test;
#[path = "llm/llm_probe_test.rs"]
mod llm_probe_test;
#[path = "worker/oci_envelope_tail_test.rs"]
mod oci_envelope_tail_test;
#[path = "llm/registry_fallback_test.rs"]
mod registry_fallback_test;
#[path = "worker/review_prompt_test.rs"]
mod review_prompt_test;
#[path = "worker/sanitise_fences_test.rs"]
mod sanitise_fences_test;
#[path = "llm/usage_extract_test.rs"]
mod usage_extract_test;
#[path = "worker/worker_result_test.rs"]
mod worker_result_test;
#[path = "worker/worker_run_test.rs"]
mod worker_run_test;
