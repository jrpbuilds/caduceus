//! GitHub API surface — HTTP client, issue model, polling, and
//! second-pass label verification.
//!
//! - [`client`] — the HTTP client, ETag cache, and rate-limit parsing.
//! - [`issue`] — `IssueKey`, `IssueDetail`, and the fetch helper.
//! - [`poll`] — repository discovery, label polling, merge outcomes.
//! - [`pr`] — pull-request wire model, list/fetch, comment create/update.
//! - [`verify`] — second-pass label verification before claiming.
//! - [`webhook_receiver`] — log-only webhook delivery core (spike).

pub mod check_run;
pub mod ci_status;
pub mod client;
pub mod fork_gate;
pub mod issue;
pub mod link_header;
pub mod merge_detect;
pub mod poll;
pub mod pr;
pub mod verify;
pub mod webhook_receiver;

// Explicit re-exports of every public symbol from each leaf module.
// Glob re-exports were rejected because two leaf modules can share a
// public symbol name (e.g. `IssueSummary` lives in both `client` and
// `poll`); the per-leaf module re-exports below are the table of
// contents for the directory.
pub use crate::github::check_run::{
    complete_check_run, create_in_progress, create_or_adopt, get_check_run, list_adopt,
    list_check_runs_for_head, supersede_complete, AdoptOutcome, CheckClientError, CheckConclusion,
    CheckLaneErrorClass, CheckRunDetail, CheckRunOutput, CheckRunsListPage, CreateOutcome,
    CHECK_OUTPUT_MAX_BYTES, CHECK_RUN_NAME, CHECK_TITLE_MAX_CHARS,
};
pub use crate::github::ci_status::{
    fetch_ci_rollup, is_safe_commit_sha, rollup, CheckRun, CheckRunApp, CheckRunsPage,
    CiLookupError, CiRollup, CombinedStatus, CHECK_RUNS_PER_PAGE, OWN_CHECK_APP_SLUG,
    OWN_CHECK_NAME,
};
pub use crate::github::client::{
    cache_key, check_voice_or_error, is_valid_etag, poll_interval_from_headers,
    rate_limit_from_headers, super_err_from_voice, AuthProvider, CacheEntry, Client,
    GitHubAppProvider, HttpCache, HttpClient, IssueSummary, PullRequest, RateLimitInfo, Response,
    StaticTokenProvider, VoiceChannel, ACCEPT_VALUE, ANON_CACHE_DISCRIMINANT,
    GITHUB_API_VERSION_HEADER, GITHUB_API_VERSION_VALUE, HTTP_CACHE_MAX_BYTES,
    HTTP_CACHE_MAX_ENTRIES, MAX_BODY_BYTES, MAX_REDIRECTS, USER_AGENT_PREFIX,
};
pub use crate::github::fork_gate::{
    classify_fork, emit_fork_gate_skip, ForkStatus, FORK_SKIP_EVENT,
};
pub use crate::github::issue::{IssueComment, IssueDetail, IssueEvent, IssueKey};
pub use crate::github::merge_detect::{
    poll_pr_head_fork_status, poll_pr_merge_status, poll_pr_merge_status_with_accept, MergeStatus,
    PrHeadForkStatus, MERGE_DETECT_ACCEPT, MERGE_WATCH_ACCEPT,
};
pub use crate::github::poll::{
    discover_watched_repos, poll_code, IssuePollDiagnostic, IssuePollOutcome,
    IssueSummary as PollIssueSummary,
};
pub use crate::github::pr::{
    create_pr_comment, fetch_pull_request, list_pull_requests, update_pr_comment,
    PullRequestBranch, PullRequestDetail, PullRequestRepo,
};
pub use crate::github::verify::{verify_trigger, SkipReason, VerifyOutcome};
