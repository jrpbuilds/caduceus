//! State domain harness: config, store, migration, retention, and
//! identity tests consolidated into one binary.

#[allow(dead_code)]
#[path = "fixtures/mod.rs"]
mod fixtures;

#[path = "state/api_base_allowlist_test.rs"]
mod api_base_allowlist_test;
#[path = "state/audit_redaction_test.rs"]
mod audit_redaction_test;
#[path = "state/cadence_test.rs"]
mod cadence_test;
#[path = "state/check_state_machine_test.rs"]
mod check_state_machine_test;
#[path = "state/ci_rejections_test.rs"]
mod ci_rejections_test;
#[path = "state/config_bootstrap_test.rs"]
mod config_bootstrap_test;
#[path = "state/config_resolution_test.rs"]
mod config_resolution_test;
#[path = "state/config_test.rs"]
mod config_test;
#[path = "state/config_token_resolution_test.rs"]
mod config_token_resolution_test;
#[path = "state/credentials_audit_test.rs"]
mod credentials_audit_test;
#[path = "state/error_test.rs"]
mod error_test;
#[path = "state/identity_test.rs"]
mod identity_test;
#[path = "state/meta_test.rs"]
mod meta_test;
#[path = "state/migrate_review_sidecars_test.rs"]
mod migrate_review_sidecars_test;
#[path = "migrate_to_sqlite_backend_test.rs"]
mod migrate_to_sqlite_backend_test;
#[path = "migrate_to_sqlite_lock_race_test.rs"]
mod migrate_to_sqlite_lock_race_test;
#[path = "state/migrate_to_sqlite_test.rs"]
mod migrate_to_sqlite_test;
#[path = "state/oci_run_test.rs"]
mod oci_run_test;
#[path = "readiness_test.rs"]
mod readiness_test;
#[path = "state/retention_test.rs"]
mod retention_test;
#[path = "state/review_activation_test.rs"]
mod review_activation_test;
#[path = "state/review_reaper_test.rs"]
mod review_reaper_test;
#[path = "state/review_store_test.rs"]
mod review_store_test;
#[path = "state/sqlite_parity_test.rs"]
mod sqlite_parity_test;
#[path = "state/sqlite_store_test.rs"]
mod sqlite_store_test;
#[path = "state/token_test.rs"]
mod token_test;
#[path = "state/validate_test.rs"]
mod validate_test;
