mod command;
mod credentials;
mod drain;
mod run;

#[cfg(unix)]
pub use credentials::{
    create_cred_tmp_dir_fd_for_tests, create_cred_tmp_dir_for_tests,
    create_cred_tmp_dir_open_fail_for_tests, cred_tmp_parent_metadata_ok_for_tests,
    reap_stale_cred_tmp_for_tests, unlinkat_dir_checked_for_tests, write_token_file_fd_for_tests,
};
pub use drain::{cap_text_for_tests, redact_and_cap_for_tests};
#[cfg(unix)]
pub use run::cred_tmp_reap_max_age_for_tests;
pub use run::{
    GitOutput, GitOutputRaw, GitRunner, DEFAULT_INHERITED_ALLOWLIST, DENIED_INHERITED_VARS,
    GIT_OUTPUT_BYTE_CAP,
};
