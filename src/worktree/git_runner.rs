// GitRunner — the single entry point for every git subprocess.

mod command;
mod credentials;
mod drain;
mod run;

pub use drain::{cap_text_for_tests, redact_and_cap_for_tests};
pub use run::{
    GitOutput, GitOutputRaw, GitRunner, DEFAULT_INHERITED_ALLOWLIST, DENIED_INHERITED_VARS,
    GIT_OUTPUT_BYTE_CAP,
};
