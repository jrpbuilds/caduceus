//! Cross-document fixtures — the canonical lists that documentation
//! and the Rust daemon must agree on.
//!
//! These lists are the **single source of truth** for cross-document
//! pinning. Public docs and the daemon's `Config` all derive their
//! names from this module.
//!
//! The companion test (`tests/architecture/docs_contract_test.rs`)
//! loads `README.md` and asserts that public artifacts reference
//! these names verbatim. The set is exhaustive on the daemon side:
//! every key listed here has a matching `pub` field on
//! `crate::infra::config::Config` and every env var listed here is
//! emitted (or denied) by `crate::worker::sanitized_env`.
//!
//! **Edit discipline.** These fixtures are part of the early-release normative
//! contract. Changing them requires updating the cross-document test in
//! `tests/architecture/docs_contract_test.rs` *and* the related public
//! documentation. Don't add to this list casually.

/// Canonical `Config` field names. Mirrors the public surface of
/// `crate::infra::config::Config`. These names appear in
/// `~/.config/caduceus/config.yaml` and the daemon's documentation.
/// The list is sorted lexicographically so operators grep-ing docs
/// find every key.
pub const CANONICAL_CONFIG_KEYS: &[&str] = &[
    "api_base",
    "auto_review",
    "comment_forbidden_strings",
    "comment_ignore_patterns",
    "discovery_max_pages",
    "dry_run",
    "executor_mode",
    "feedback_author_allowlist",
    "github_token",
    "http_timeout_seconds",
    "log_keep_files",
    "log_max_bytes",
    "log_path",
    "max_retries_per_issue",
    "max_reviews_per_tick",
    "poll_interval_seconds",
    "reduced_containment_acknowledged",
    "retry_backoff_seconds",
    "run_retention_days",
    "sandbox",
    "stale_run_hours",
    "state_dir",
    "ticket_label_code",
    "transcript_max_bytes",
    "watched_repos",
    "workdir_base",
    "worker_command",
    "worker_env_allowlist",
    "worker_timeout_seconds",
];

/// `CADUCEUS_LLM_*` env vars read by the daemon itself (Phase 0.4).
/// Env-only by design (R04): never YAML keys, never worker env.
/// `CADUCEUS_LLM_MODEL` has no silent default for the future engine;
/// Phase 0 loading stays permissive when it is unset.
pub const CANONICAL_LLM_ENV_VARS: &[&str] = &[
    "CADUCEUS_LLM_API_KEY",
    "CADUCEUS_LLM_BASE_URL",
    "CADUCEUS_LLM_MODEL",
    "CADUCEUS_LLM_MODEL_VERIFIER",
];

/// Canonical worker environment variable names exported by the daemon.
/// This is the full **union** across both target paths:
/// the 10 historical issue-path names plus `CADUCEUS_WORK_TARGET` and
/// the four `CADUCEUS_PR_*` names. The exact per-path emission sets
/// are pinned by [`CANONICAL_WORKER_ENV_VARS_ISSUE_PATH`] and
/// [`CANONICAL_WORKER_ENV_VARS_PR_PATH`]; the union exists so the
/// per-path fixtures assert byte-for-byte emission against one
/// required-name list.
pub const CANONICAL_WORKER_ENV_VARS: &[&str] = &[
    "CADUCEUS_BRANCH_NAME",
    "CADUCEUS_CONTEXT_JSON",
    "CADUCEUS_ISSUE_BODY",
    "CADUCEUS_ISSUE_LABELS_JSON",
    "CADUCEUS_ISSUE_NUMBER",
    "CADUCEUS_ISSUE_REPO",
    "CADUCEUS_ISSUE_TITLE",
    "CADUCEUS_RUN_ID",
    "CADUCEUS_WORKTREE_PATH",
    "CADUCEUS_RESULT_PATH",
    "CADUCEUS_WORK_TARGET",
    "CADUCEUS_PR_BASE_SHA",
    "CADUCEUS_PR_HEAD_SHA",
    "CADUCEUS_PR_NUMBER",
    "CADUCEUS_PR_REPO",
];

/// Exact `CADUCEUS_*` set emitted for an **issue-target** run — the
/// byte-for-byte early-release contract (no `CADUCEUS_WORK_TARGET`, no
/// `CADUCEUS_PR_*`). `sanitized_env`'s issue arm and the OCI issue
/// arm both emit exactly this set.
pub const CANONICAL_WORKER_ENV_VARS_ISSUE_PATH: &[&str] = &[
    "CADUCEUS_BRANCH_NAME",
    "CADUCEUS_CONTEXT_JSON",
    "CADUCEUS_ISSUE_BODY",
    "CADUCEUS_ISSUE_LABELS_JSON",
    "CADUCEUS_ISSUE_NUMBER",
    "CADUCEUS_ISSUE_REPO",
    "CADUCEUS_ISSUE_TITLE",
    "CADUCEUS_RUN_ID",
    "CADUCEUS_WORKTREE_PATH",
    "CADUCEUS_RESULT_PATH",
];

/// Exact `CADUCEUS_*` set emitted for a **PR-target** run:
/// the `pr` mode marker plus the four `CADUCEUS_PR_*` values and the
/// shared run/context/worktree/result vars. No `CADUCEUS_ISSUE_*`, no
/// `CADUCEUS_ISSUE_ID` (an OCI-only issue-path compat var), no
/// `CADUCEUS_BRANCH_NAME`.
pub const CANONICAL_WORKER_ENV_VARS_PR_PATH: &[&str] = &[
    "CADUCEUS_CONTEXT_JSON",
    "CADUCEUS_PR_BASE_SHA",
    "CADUCEUS_PR_HEAD_SHA",
    "CADUCEUS_PR_NUMBER",
    "CADUCEUS_PR_REPO",
    "CADUCEUS_RESULT_PATH",
    "CADUCEUS_RUN_ID",
    "CADUCEUS_WORKTREE_PATH",
    "CADUCEUS_WORK_TARGET",
];

/// Default allowlist for the worker environment (the worker-result
/// contract in `src/worker/worker_contract.rs`). Operators may extend
/// `worker_env_allowlist`; the daemon's `validate_worker_env_allowlist`
/// rejects partial matches and credential names. They describe what
/// the daemon *preserves* from the parent environment when starting
/// the worker.
pub const DEFAULT_ALLOWLIST_EXACT_ENV_NAMES: &[&str] = &[
    "HOME", "LANG", "LC_ALL", "PATH", "SHELL", "TERM", "TMPDIR", "USER",
];

/// Default allowlist prefix patterns (single terminal `*`). Mirrors
/// `crate::worker::DEFAULT_ALLOWLIST_PREFIXES`.
pub const DEFAULT_ALLOWLIST_PREFIX_ENV_PATTERNS: &[&str] =
    &["ANTHROPIC_*", "OPENAI_*", "OPENCODE_*", "OPENROUTER_*"];

/// Hard-deny env names: never reach the worker even when operators add
/// them to `worker_env_allowlist`. Mirrors
/// `crate::worker::DENIED_EXACT_VARS` plus the legacy
/// `AUTO_ISSUE_GITHUB_TOKEN` alias.
pub const DENIED_ENV_NAMES: &[&str] = &[
    "AUTO_ISSUE_GITHUB_TOKEN",
    "CADUCEUS_GITHUB_APP_PRIVATE_KEY",
    "CADUCEUS_GITHUB_TOKEN",
    "CADUCEUS_LLM_API_KEY",
    "GH_TOKEN",
    "GITHUB_TOKEN",
];
