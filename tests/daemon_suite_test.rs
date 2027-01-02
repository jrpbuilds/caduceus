//! Daemon domain harness: tick dispatch, scheduler, review
//! discovery, and drain tests consolidated into one binary.

#[allow(dead_code)]
#[path = "fixtures/config_support.rs"]
mod config_support;
#[allow(dead_code)]
#[path = "review/event_capture.rs"]
mod event_capture;
#[allow(dead_code)]
#[path = "fixtures/mod.rs"]
mod fixtures;
#[allow(dead_code)]
#[path = "fixtures/git_remote.rs"]
mod git_remote;
#[allow(dead_code)]
#[path = "fixtures/review_support.rs"]
mod review_support;

#[path = "scheduler/admission_guard_test.rs"]
mod admission_guard_test;
#[path = "scheduler/circuit_test.rs"]
mod circuit_test;
#[path = "scheduler/cross_process_lease_test.rs"]
mod cross_process_lease_test;
#[path = "daemon/display_test.rs"]
mod display_test;
#[path = "daemon/drain_test.rs"]
mod drain_test;
#[path = "daemon/fork_routing_test.rs"]
mod fork_routing_test;
#[path = "daemon/llm_circuit_test.rs"]
mod llm_circuit_test;
#[path = "tick/merge_watch_test.rs"]
mod merge_watch_test;
#[path = "scheduler/per_repo_parallelism_test.rs"]
mod per_repo_parallelism_test;
#[path = "scheduler/pool_test.rs"]
mod pool_test;
#[path = "daemon/pr_surface_test.rs"]
mod pr_surface_test;
#[path = "daemon/review_ci_gate_test.rs"]
mod review_ci_gate_test;
#[path = "tick/review_claim_dispatch_test.rs"]
mod review_claim_dispatch_test;
#[path = "daemon/review_discovery_test.rs"]
mod review_discovery_test;
#[path = "tick/review_drain_test.rs"]
mod review_drain_test;
#[path = "daemon/review_rate_limit_shed_test.rs"]
mod review_rate_limit_shed_test;
#[path = "tick/review_skip_route_test.rs"]
mod review_skip_route_test;
#[path = "daemon/runtime_path_test.rs"]
mod runtime_path_test;
#[path = "scheduler/scheduler_leadership_test.rs"]
mod scheduler_leadership_test;
#[path = "scheduler/scheduler_leases_test.rs"]
mod scheduler_leases_test;
#[path = "daemon/startup_test.rs"]
mod startup_test;
#[path = "daemon/status_test.rs"]
mod status_test;
#[path = "daemon/tick_dispatch_test.rs"]
mod tick_dispatch_test;
#[path = "daemon/tick_outcome_fold_test.rs"]
mod tick_outcome_fold_test;
