//! CLI domain harness: help, display, logging, and review-command
//! tests consolidated into one binary.

#[allow(dead_code)]
#[path = "fixtures/mod.rs"]
mod fixtures;

#[path = "cli/bare_help_test.rs"]
mod bare_help_test;
#[path = "cli/display_render_test.rs"]
mod display_render_test;
#[path = "cli/logs_command_test.rs"]
mod logs_command_test;
#[path = "cli/man_page_test.rs"]
mod man_page_test;
#[path = "cli/review_cli_test.rs"]
mod review_cli_test;
#[path = "cli/review_mutations_test.rs"]
mod review_mutations_test;
#[path = "cli/run_logging_test.rs"]
mod run_logging_test;
#[path = "cli/ui_subprocess_test.rs"]
mod ui_subprocess_test;
#[path = "cli/ui_system_test.rs"]
mod ui_system_test;
#[path = "cli/verifier_advisory_test.rs"]
mod verifier_advisory_test;
