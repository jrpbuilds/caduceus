//! Review engine domain harness: capture, lanes, dedupe, eval,
//! sticky publication, and verifier tests in one binary.

#[allow(dead_code)]
#[path = "fixtures/mod.rs"]
mod fixtures;
#[allow(dead_code)]
#[path = "fixtures/git_commit.rs"]
mod git_commit;
#[path = "review/lifecycle_harness.rs"]
mod harness;
#[allow(dead_code)]
#[path = "replay/stats.rs"]
mod stats;

pub use harness::review_support;

#[path = "review/capture_query_test.rs"]
mod capture_query_test;
#[path = "review/check_lane_test.rs"]
mod check_lane_test;
#[path = "review/check_outcome_test.rs"]
mod check_outcome_test;
#[path = "review/claim_uniqueness_test.rs"]
mod claim_uniqueness_test;
#[path = "review/completion_dedup_tick_test.rs"]
mod completion_dedup_tick_test;
#[path = "review/coverage_visibility_test.rs"]
mod coverage_visibility_test;
#[path = "review/crash_recovery_test.rs"]
mod crash_recovery_test;
#[path = "review/degraded_notes_test.rs"]
mod degraded_notes_test;
#[path = "review/engine_dedupe_test.rs"]
mod engine_dedupe_test;
#[path = "review/engine_eval_test.rs"]
mod engine_eval_test;
#[path = "review/engine_prep_test.rs"]
mod engine_prep_test;
#[path = "review/engine_slice_test.rs"]
mod engine_slice_test;
#[path = "review/engine_tools_test.rs"]
mod engine_tools_test;
#[path = "review/engine_wiring_test.rs"]
mod engine_wiring_test;
#[path = "review/eval_harness_test.rs"]
mod eval_harness_test;
#[path = "review/eval_seed_corpus_test.rs"]
mod eval_seed_corpus_test;
#[path = "review/finalizer_test.rs"]
mod finalizer_test;
#[path = "review/gate_mode_test.rs"]
mod gate_mode_test;
#[path = "review/lanes_test.rs"]
mod lanes_test;
#[path = "review/legweight_test.rs"]
mod legweight_test;
#[path = "review/out_of_order_test.rs"]
mod out_of_order_test;
#[path = "review/pack_registry_test.rs"]
mod pack_registry_test;
#[path = "review/prime_trim_test.rs"]
mod prime_trim_test;
#[path = "review/publication_restart_test.rs"]
mod publication_restart_test;
#[path = "review/review_domain_test.rs"]
mod review_domain_test;
#[path = "review/review_result_validation_test.rs"]
mod review_result_validation_test;
#[path = "review/review_schema_v3_test.rs"]
mod review_schema_v3_test;
#[path = "review/stage_legs_test.rs"]
mod stage_legs_test;
#[path = "review/static_analysis_test.rs"]
mod static_analysis_test;
#[path = "review/sticky_comment_publish_test.rs"]
mod sticky_comment_publish_test;
#[path = "review/sticky_hybrid_test.rs"]
mod sticky_hybrid_test;
#[path = "review/sticky_table_v2_test.rs"]
mod sticky_table_v2_test;
#[path = "review/sticky_verdict_first_test.rs"]
mod sticky_verdict_first_test;
#[path = "review/synth_ceiling_test.rs"]
mod synth_ceiling_test;
#[path = "review/terminal_paths_test.rs"]
mod terminal_paths_test;
#[path = "review/usd_ceiling_test.rs"]
mod usd_ceiling_test;
#[path = "review/verifier_gate_test.rs"]
mod verifier_gate_test;
#[path = "review/verifier_test.rs"]
mod verifier_test;
