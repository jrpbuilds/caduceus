//! GitHub API domain harness: client, auth, pagination, and
//! webhook tests consolidated into one binary.

#[allow(dead_code)]
#[path = "fixtures/mod.rs"]
mod fixtures;

#[path = "github/app_401_refresh_test.rs"]
mod app_401_refresh_test;
#[path = "github/app_discovery_test.rs"]
mod app_discovery_test;
#[path = "github/app_provider_test.rs"]
mod app_provider_test;
#[path = "github/app_tick_auth_test.rs"]
mod app_tick_auth_test;
#[path = "github/app_transport_guard_test.rs"]
mod app_transport_guard_test;
#[path = "github/auth_provider_test.rs"]
mod auth_provider_test;
#[path = "github/check_run_client_test.rs"]
mod check_run_client_test;
#[path = "github/ci_status_test.rs"]
mod ci_status_test;
#[path = "github/client_identity_test.rs"]
mod client_identity_test;
#[path = "github/discovery_pagination_test.rs"]
mod discovery_pagination_test;
#[path = "github/fork_gate_test.rs"]
mod fork_gate_test;
#[path = "github/github_client_test.rs"]
mod github_client_test;
#[path = "github/http_cache_bounds_test.rs"]
mod http_cache_bounds_test;
#[path = "github/issue_detail_test.rs"]
mod issue_detail_test;
#[path = "github/merge_detect_test.rs"]
mod merge_detect_test;
#[path = "github/pagination_origin_test.rs"]
mod pagination_origin_test;
#[path = "github/pr_fixtures_test.rs"]
mod pr_fixtures_test;
#[path = "github/pr_wire_test.rs"]
mod pr_wire_test;
#[path = "github/prompt_test.rs"]
mod prompt_test;
#[path = "github/rate_limit_test.rs"]
mod rate_limit_test;
#[path = "github/voice_rule_test.rs"]
mod voice_rule_test;
