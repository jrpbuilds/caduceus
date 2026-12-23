//! Worker invocation and result schema.
//!
//! Only three container paths are writable: `/workspace` (read-write
//! host worktree mount), `/output` (read-write host run-output mount),
//! and `/tmp` (bounded tmpfs). Every other path is read-only or
//! inaccessible; nothing may depend on writing elsewhere.
//!
//! The OCI environment assembly
//! (`crate::executor::sandbox_spec::environment`) exports exactly
//! the daemon-owned `CADUCEUS_*`
//! variables pinned by `crate::infra::fixtures::CANONICAL_WORKER_ENV_VARS`
//! (union), `CANONICAL_WORKER_ENV_VARS_ISSUE_PATH`, and
//! `CANONICAL_WORKER_ENV_VARS_PR_PATH`. Issue runs emit the
//! historical issue set byte-for-byte; PR runs emit
//! `CADUCEUS_WORK_TARGET=pr` plus the four
//! `CADUCEUS_PR_*` variables and never `CADUCEUS_ISSUE_*` /
//! `CADUCEUS_BRANCH_NAME`.
//!
//! The worker writes its result to `CADUCEUS_RESULT_PATH` (hard-required
//! on the PR path; issue runs fall back to `<worktree>/worker-result.json`).
//! The daemon reads it via [`parse_result_file`] /
//! [`parse_review_result_file`] (`O_NOFOLLOW`, regular-file check, size
//! cap before allocation). Rejections wrap as `CaduceusError::Worker` so
//! logging and retry can branch on the operation label.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs::OpenOptions;
use std::io::Read;
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use crate::github::issue::IssueKey;
use crate::infra::error::{CaduceusError, CaduceusResult};
use crate::review::ReviewTarget;

pub const CONTAINER_WORKSPACE_PATH: &str = "/workspace";

pub const CONTAINER_OUTPUT_PATH: &str = "/output";

/// Result file name: under `CADUCEUS_RESULT_PATH`'s parent on the host,
/// under `CONTAINER_OUTPUT_PATH` in the container.
pub const WORKER_RESULT_FILE: &str = "worker-result.json";

pub const MAX_RESULT_FILE_BYTES: u64 = 1 << 20;

/// Sized above the ~2.9 MiB sum of the decoded per-field caps (100
/// findings × (title 256 + body 16 KiB + path 4096 + remediation
/// 8 KiB) + 64 KiB summary) so every caps-valid document fits the
/// read; escape-heavy serialisations beyond it fail at the read.
pub const MAX_REVIEW_RESULT_FILE_BYTES: u64 = 4 << 20;

pub const MAX_SUMMARY_BYTES: usize = 64 * 1024;

pub const MAX_PULL_REQUEST_TITLE_CHARS: usize = 256;

pub const MAX_ARTIFACT_KEY_LEN: usize = 128;

pub const MAX_ARTIFACTS: usize = 100;

/// Exact names denied even when an operator allowlists them.
const DENIED_EXACT_VARS: &[&str] = &[
    "GITHUB_TOKEN",
    "GH_TOKEN",
    "CADUCEUS_GITHUB_TOKEN",
    "AUTO_ISSUE_GITHUB_TOKEN",
    "CADUCEUS_LLM_API_KEY",
    "CADUCEUS_GITHUB_APP_PRIVATE_KEY",
];

/// A `CADUCEUS_*` name containing either marker (matched
/// case-insensitively, hence lowercase) is daemon-internal:
/// the daemon's resolved GitHub token and signing material must
/// never reach the worker.
const INTERNAL_SECRET_MARKERS: &[&str] = &["secret", "token"];

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerResult {
    pub status: WorkerStatus,
    pub summary: String,
    pub commit_message: String,
    pub pull_request_title: String,
    #[serde(default)]
    pub artifacts: BTreeMap<String, serde_json::Value>,
    /// Retained so pre-upgrade result files still parse under
    /// `deny_unknown_fields` (see `src/state/queue/legacy_investigation.rs`).
    /// On investigation tickets the finalizer ignores
    /// `commit_message`/`pull_request_title` even though the schema
    /// still requires them.
    #[serde(default)]
    pub investigation: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkerStatus {
    Success,
    Failure,
}

/// Every env-bound PR string must be non-empty and NUL-free and the
/// PR number positive; `base_ref`/`merge_base` never enter the env.
/// `pub(crate)` so the OCI env assembly reuses this single authority.
pub(crate) fn validate_pr_env(pr: &ReviewTarget) -> CaduceusResult<()> {
    for (field, value) in [
        ("pr.repository.owner", pr.repository.owner.as_str()),
        ("pr.repository.repo", pr.repository.repo.as_str()),
        ("pr.base_sha", pr.base_sha.as_str()),
        ("pr.head_sha", pr.head_sha.as_str()),
    ] {
        if value.trim().is_empty() {
            return Err(CaduceusError::Config(format!("{field} must not be empty")));
        }
        if value.contains('\0') {
            return Err(CaduceusError::Config(format!("{field} contains NUL")));
        }
    }
    if pr.pull_request == 0 {
        return Err(CaduceusError::Config(
            "pr.pull_request must be greater than 0".to_string(),
        ));
    }
    Ok(())
}

/// Credential or daemon-internal name the worker must never see;
/// deny always wins over the allowlist. `pub(crate)` so the OCI
/// env paths reuse this single deny authority instead of copying it.
/// Matching is case-insensitive (#829 G4): a lowercase/mixed-case
/// variant of a denied credential name is denied exactly like the
/// canonical uppercase form.
pub(crate) fn denied_name(name: &OsStr) -> bool {
    let bytes = name.as_bytes();
    for denied in DENIED_EXACT_VARS {
        if bytes.eq_ignore_ascii_case(denied.as_bytes()) {
            return true;
        }
    }
    // Case-folded copy for the substring/prefix rules below.
    let lowered: Vec<u8> = bytes.iter().map(|b| b.to_ascii_lowercase()).collect();
    // Both substrings required (case-insensitive). Catches
    // MY_GITHUB_TOKEN, my_github_token, GITHUB_API_TOKEN, …
    let contains_github = contains_subslice(&lowered, b"github");
    let contains_token = contains_subslice(&lowered, b"token");
    if contains_github && contains_token {
        return true;
    }
    // The daemon's LLM namespace (endpoint, models, key) never
    // reaches a worker; broader than the exact key entry above.
    if lowered.starts_with(b"caduceus_llm_") {
        return true;
    }
    // Any variable whose name advertises private-key material.
    if contains_subslice(&lowered, b"private_key") {
        return true;
    }
    // Daemon-internal: any `CADUCEUS_*` whose name contains a
    // SECRET or TOKEN marker (case-insensitive). The GitHub
    // token, signing key, and any future bearer material all
    // sit behind this rule.
    if lowered.starts_with(b"caduceus_") {
        for marker in INTERNAL_SECRET_MARKERS {
            if contains_subslice(&lowered, marker.as_bytes()) {
                return true;
            }
        }
    }
    false
}

fn contains_subslice(haystack: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() || haystack.len() < needle.len() {
        return needle.is_empty();
    }
    haystack
        .windows(needle.len())
        .any(|window| window == needle)
}

pub fn parse_result_file(path: &Path, issue: &IssueKey) -> CaduceusResult<WorkerResult> {
    let bytes =
        read_capped_file(path, MAX_RESULT_FILE_BYTES).map_err(|err| CaduceusError::Worker {
            context: "read",
            stderr: format!("{}: {err}", path.display()),
        })?;
    let mut result: WorkerResult =
        serde_json::from_slice(&bytes).map_err(|err| CaduceusError::Worker {
            context: "parse",
            stderr: format!("{}: {err}", path.display()),
        })?;
    result.pull_request_title = truncate_pull_request_title(&result.pull_request_title);
    validate_worker_result(&result, issue).map_err(|err| CaduceusError::Worker {
        context: "validate",
        stderr: format!("{}: {err}", path.display()),
    })?;
    Ok(result)
}

/// Same read-side invariants as [`parse_result_file`], then strict
/// validation via [`crate::review::parse_review_result`]
/// (`schema_version`, presence, verdict consistency, caps, path/line).
///
/// Every rejection is an execution failure: read, non-UTF-8, JSON,
/// cap, and verdict/presence/path/line errors wrap as `Worker`
/// (stage-labelled in `context`), except an unknown `schema_version`,
/// which propagates as the typed [`CaduceusError::ReviewSchemaVersion`]
/// for callers to match.
///
/// A `status: "failure"` document with no `review` still parses (the
/// run did not execute; the tick owns the retry call), and a
/// `verdict: "fail"` review is a successful execution, never encoded
/// as `status: "failure"`.
pub fn parse_review_result_file(path: &Path) -> CaduceusResult<crate::review::ReviewResult> {
    let bytes = read_capped_file(path, MAX_REVIEW_RESULT_FILE_BYTES).map_err(|err| {
        CaduceusError::Worker {
            context: "read",
            stderr: format!("{}: {err}", path.display()),
        }
    })?;
    let text = std::str::from_utf8(&bytes).map_err(|err| CaduceusError::Worker {
        context: "parse",
        stderr: format!("{}: {err}", path.display()),
    })?;
    crate::review::parse_review_result(text).map_err(|err| match err {
        CaduceusError::ReviewSchemaVersion { .. } => err,
        other => CaduceusError::Worker {
            context: "validate",
            stderr: format!("{}: {other}", path.display()),
        },
    })
}

pub fn validate_worker_result(result: &WorkerResult, _issue: &IssueKey) -> CaduceusResult<()> {
    validate_required_string("summary", &result.summary, MAX_SUMMARY_BYTES)?;
    validate_commit_message(&result.commit_message)?;
    validate_pull_request_title(&result.pull_request_title)?;
    validate_artifacts(&result.artifacts)?;
    Ok(())
}

fn validate_required_no_length(field: &str, value: &str) -> CaduceusResult<()> {
    if value.contains('\0') {
        return Err(CaduceusError::Config(format!("{field} contains NUL")));
    }
    if value.trim().is_empty() {
        return Err(CaduceusError::Config(format!("{field} is empty")));
    }
    Ok(())
}

fn validate_required_string(field: &str, value: &str, max: usize) -> CaduceusResult<()> {
    validate_required_no_length(field, value)?;
    if value.len() > max {
        return Err(CaduceusError::Config(format!(
            "{field} exceeds limit of {max} bytes (got {})",
            value.len()
        )));
    }
    Ok(())
}

fn validate_commit_message(value: &str) -> CaduceusResult<()> {
    validate_required_no_length("commit_message", value)?;
    if contains_control_other_than_newline(value) {
        return Err(CaduceusError::Config(
            "commit_message contains control characters".to_string(),
        ));
    }
    Ok(())
}

fn validate_pull_request_title(value: &str) -> CaduceusResult<()> {
    validate_required_no_length("pull_request_title", value)?;
    if value.contains('\n') {
        return Err(CaduceusError::Config(
            "pull_request_title must be a single line".to_string(),
        ));
    }
    if contains_control(value) {
        return Err(CaduceusError::Config(
            "pull_request_title contains control characters".to_string(),
        ));
    }
    if value.chars().count() > MAX_PULL_REQUEST_TITLE_CHARS {
        return Err(CaduceusError::Config(format!(
            "pull_request_title exceeds limit of {MAX_PULL_REQUEST_TITLE_CHARS} characters (got {})",
            value.chars().count()
        )));
    }
    Ok(())
}

pub fn truncate_pull_request_title(title: &str) -> String {
    if title.chars().count() <= MAX_PULL_REQUEST_TITLE_CHARS {
        return title.to_string();
    }
    title
        .chars()
        .take(MAX_PULL_REQUEST_TITLE_CHARS - 1)
        .collect::<String>()
        + "…"
}

fn contains_control(value: &str) -> bool {
    value.chars().any(|c| c.is_control())
}

fn contains_control_other_than_newline(value: &str) -> bool {
    value
        .chars()
        .any(|c| c.is_control() && c != '\n' && c != '\r')
}

fn validate_artifacts(artifacts: &BTreeMap<String, serde_json::Value>) -> CaduceusResult<()> {
    if artifacts.len() > MAX_ARTIFACTS {
        return Err(CaduceusError::Config(format!(
            "artifacts exceeds limit of {MAX_ARTIFACTS} entries (got {})",
            artifacts.len()
        )));
    }
    for key in artifacts.keys() {
        if key.is_empty() {
            return Err(CaduceusError::Config("artifact key is empty".to_string()));
        }
        if key.len() > MAX_ARTIFACT_KEY_LEN {
            return Err(CaduceusError::Config(format!(
                "artifact key exceeds limit of {MAX_ARTIFACT_KEY_LEN} chars (got {})",
                key.len()
            )));
        }
        if contains_control(key) {
            return Err(CaduceusError::Config(
                "artifact key contains control characters".to_string(),
            ));
        }
    }
    Ok(())
}

/// Read at most *cap* bytes: `O_NOFOLLOW|O_NONBLOCK` open,
/// regular-file check. `O_NONBLOCK` is load-bearing: a plain
/// `O_RDONLY` open of a FIFO blocks until a writer appears,
/// so the regular-file check below would never run on a
/// FIFO planted at a container-writable result path — the
/// daemon tick would wedge in `open` holding its lock.
/// Once fstat proves a regular file, `O_NONBLOCK` is cleared
/// (it is a no-op on regular files) before reading.
/// Read-side failures are `CaduceusError::Config` (callers map them
/// to their own stage-labelled error).
#[allow(unsafe_code)]
pub(crate) fn read_capped_file(path: &Path, cap: u64) -> CaduceusResult<Vec<u8>> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(|err| CaduceusError::Config(format!("open {}: {err}", path.display())))?;
    let meta = file
        .metadata()
        .map_err(|err| CaduceusError::Config(format!("stat {}: {err}", path.display())))?;
    if !meta.is_file() {
        return Err(CaduceusError::Config(format!(
            "{} is not a regular file",
            path.display()
        )));
    }
    // Proven regular: restore blocking reads for the capped
    // read (regular files ignore `O_NONBLOCK`, but keep the
    // fd state exactly as a plain open would leave it).
    let fd = file.as_raw_fd();
    // SAFETY: `fd` is owned by `file` for this scope; F_GETFL
    // only reads flags and F_SETFL only toggles `O_NONBLOCK`.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags & !libc::O_NONBLOCK) } < 0 {
        return Err(CaduceusError::Config(format!(
            "clear O_NONBLOCK {}: {}",
            path.display(),
            std::io::Error::last_os_error()
        )));
    }
    if meta.len() > cap {
        return Err(CaduceusError::Config(format!(
            "{} exceeds cap of {cap} bytes (got {})",
            path.display(),
            meta.len()
        )));
    }
    let mut buf = Vec::with_capacity(meta.len() as usize);
    let mut handle = file.take(cap);
    handle
        .read_to_end(&mut buf)
        .map_err(|err| CaduceusError::Config(format!("read {}: {err}", path.display())))?;
    Ok(buf)
}
