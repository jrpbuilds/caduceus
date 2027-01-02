//! Infrastructure and misc domain harness: config policy, security
//! posture, replay stats, and pricing tests in one binary.

#[allow(dead_code)]
#[path = "fixtures/config_support.rs"]
mod config_support;
#[allow(dead_code)]
#[path = "fixtures/mod.rs"]
mod fixtures;
#[allow(dead_code)]
#[path = "fixtures/git_commit.rs"]
mod git_commit;
#[allow(dead_code)]
#[path = "unit/h0_aggregator.rs"]
mod h0_aggregator;
#[allow(dead_code)]
#[path = "fixtures/review_support.rs"]
mod review_support;
#[allow(dead_code)]
#[path = "replay/stats.rs"]
mod stats;
#[allow(dead_code)]
#[path = "executor/support/mod.rs"]
mod support;

#[path = "security/corpus_test.rs"]
mod corpus_test;
#[path = "infra/error_classify_test.rs"]
mod error_classify_test;
#[path = "security/fork_adversarial_test.rs"]
mod fork_adversarial_test;
#[path = "config/fork_policy_test.rs"]
mod fork_policy_test;
#[path = "unit/h0_aggregator_test.rs"]
mod h0_aggregator_test;
#[path = "infra/config_test.rs"]
mod infra_config_test;
#[path = "config/llm_env_test.rs"]
mod llm_env_test;
#[path = "replay/paired_replay_test.rs"]
mod paired_replay_test;
#[path = "security/posture_catalogue_test.rs"]
mod posture_catalogue_test;
#[path = "infra/config/pre_3_0_bounds_test.rs"]
mod pre_3_0_bounds_test;
#[path = "infra/pricing_test.rs"]
mod pricing_test;
#[path = "config/publication_mode_test.rs"]
mod publication_mode_test;
#[path = "repro_signature_test.rs"]
mod repro_signature_test;
#[path = "infra/config/review_config_test.rs"]
mod review_config_test;
#[path = "config/review_engine_config_test.rs"]
mod review_engine_config_test;
#[path = "infra/config/sandbox_config_test.rs"]
mod sandbox_config_test;
#[path = "config/sandbox_pass_env_test.rs"]
mod sandbox_pass_env_test;
#[path = "config/token_gh_warning_test.rs"]
mod token_gh_warning_test;
#[path = "security/user_agent_registry_test.rs"]
mod user_agent_registry_test;
#[path = "eval/verifier_shadow_test.rs"]
mod verifier_shadow_test;
