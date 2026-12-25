//! Caduceus 3.0 config migration tables and scan.
//!
//! The tables below are the single source for the named load
//! errors and the `doctor --config-check` checklist, so the two
//! surfaces never diverge. Load hard-fails every listed key
//! (presence only, no dual-read); the scan walks an
//! already-unwrapped section for the doctor preview, whose
//! legacy-section probe still unwraps a wrapped file so its
//! contents can be listed.

use serde_yaml::Value;

use crate::infra::error::{CaduceusError, CaduceusResult};

/// Whether a 3.0 migration finding removes or renames a key.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MigrationFindingKind {
    Removed,
    Renamed,
}

impl MigrationFindingKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            MigrationFindingKind::Removed => "removed",
            MigrationFindingKind::Renamed => "renamed",
        }
    }
}

/// One migration finding: a config key that 3.0 removes or renames.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MigrationFinding {
    pub key: String,
    pub kind: MigrationFindingKind,
    pub message: String,
}

/// Keys deleted in 3.0: `(key, operator-facing message)`.
pub const REMOVED_IN_3_0: &[(&str, &str)] = &[
    ("archive_on_retry", "removed — issue retries are gone"),
    ("attic_retention_days", "removed — the attic is gone"),
    (
        "comment_ignore_patterns",
        "removed — issue-context builder is gone",
    ),
    (
        "executor_mode",
        "removed — the default in-process engine needs no `sandbox:` block; `sandbox:` is required only for `review.engine: oci` or when `review:` is omitted",
    ),
    (
        "github_token",
        "removed — never store tokens in YAML; auth comes from the environment / GitHub App",
    ),
    (
        "git_author_email",
        "removed — the review-only daemon commits/pushes nothing as the operator",
    ),
    (
        "git_author_name",
        "removed — the review-only daemon commits/pushes nothing as the operator",
    ),
    (
        "max_issues_per_tick",
        "removed — ticket work is gone; use max_reviews_per_tick for review admission",
    ),
    (
        "reduced_containment_acknowledged",
        "removed — there is no reduced-containment mode; the default in-process engine needs no `sandbox:` block (`sandbox:` is required only for `review.engine: oci` or when `review:` is omitted)",
    ),
    (
        "remove_label_on_completion",
        "removed — ticket work is gone",
    ),
    (
        "ticket_label_code",
        "removed — ticket work is gone; reviews need no label",
    ),
    (
        "worker_command",
        "removed — 3.0 review runs in-process or via the OCI binary worker; there is no host worker command",
    ),
    (
        "worker_env_allowlist",
        "removed — the daemon reads CADUCEUS_LLM_* itself; no credential is passed to a worker",
    ),
    (
        "workdir_base",
        "removed — review worktrees live under repo_storage_root; delete this key",
    ),
];

/// Operator-facing removal message for one deleted key, if any.
/// Load-time intercept carriers (`Config::from_raw`) reuse these
/// strings so the doctor checklist and the load error never diverge.
pub fn removed_in_3_0_message(key: &str) -> Option<&'static str> {
    REMOVED_IN_3_0
        .iter()
        .find(|(k, _)| *k == key)
        .map(|(_, message)| *message)
}

/// Keys renamed in 3.0: `(old key, new key, suffix appended to
/// "renamed to {new}")`.
pub const RENAMED_IN_3_0: &[(&str, &str, &str)] = &[
    (
        "auto_review",
        "review",
        " (auto_review.enabled is dropped; the block's presence enables review)",
    ),
    (
        "max_retries_per_issue",
        "max_attempts_per_review",
        " (it already governs review retries)",
    ),
    ("worker_instruction", "review.instruction", ""),
    ("worker_timeout_seconds", "run_timeout_seconds", ""),
];

/// Special message for `executor_mode: trusted_host`.
pub(crate) const EXECUTOR_MODE_TRUSTED_HOST_MESSAGE: &str = "removed in 3.0 — trusted_host execution is deleted; configure `sandbox:` for OCI execution (or use the in-process review engine)";

/// Message for a dropped `review.enabled`: presence enables review.
pub(crate) const REVIEW_ENABLED_REMOVED_MESSAGE: &str =
    "removed — review.enabled is dropped (presence of the review: block enables review)";

/// Message for a dropped `auto_review.enabled`: presence enables review.
pub const AUTO_REVIEW_ENABLED_REMOVED_MESSAGE: &str =
    "removed — auto_review.enabled is dropped (presence of the review: block enables review)";

/// Message for the cut top-level `caduceus:` wrapper heading.
/// Nested sections (`review:`, `sandbox:`, `github_app:`) are
/// unchanged; only the wrapper heading is removed.
pub const CADUCEUS_WRAPPER_MESSAGE: &str = "removed — the top-level `caduceus:` wrapper is cut in 3.0; flatten the file (nested sections such as `review:`, `sandbox:`, and `github_app:` are unchanged)";

/// Operator-facing rename message for one renamed key, if any:
/// `renamed to {new}{suffix}`, matching the scan finding wording.
pub fn renamed_in_3_0_message(key: &str) -> Option<String> {
    RENAMED_IN_3_0
        .iter()
        .find(|(old, _, _)| *old == key)
        .map(|(_, replacement, suffix)| format!("renamed to {replacement}{suffix}"))
}

/// Scan an already-unwrapped `caduceus:` section (or standalone
/// root) for 3.0 removals/renames. Findings are sorted by key.
/// Unknown keys are ignored — serde load still owns unknown-field
/// validation. Values are irrelevant (presence only), except the
/// `executor_mode: trusted_host` special case.
pub fn scan_config_migration_3_0(section: &Value) -> CaduceusResult<Vec<MigrationFinding>> {
    let map = section.as_mapping().ok_or_else(|| {
        CaduceusError::Config(
            "config section must be a YAML mapping for the 3.0 migration scan".to_string(),
        )
    })?;
    let present = |key: &str| map.contains_key(Value::String(key.to_string()));
    let mut findings = Vec::new();
    for (key, message) in REMOVED_IN_3_0 {
        if present(key) {
            let message = if *key == "executor_mode"
                && map
                    .get(Value::String("executor_mode".to_string()))
                    .and_then(Value::as_str)
                    == Some("trusted_host")
            {
                EXECUTOR_MODE_TRUSTED_HOST_MESSAGE
            } else {
                message
            };
            findings.push(MigrationFinding {
                key: (*key).to_string(),
                kind: MigrationFindingKind::Removed,
                message: (*message).to_string(),
            });
        }
    }
    for (key, replacement, suffix) in RENAMED_IN_3_0 {
        if present(key) {
            findings.push(MigrationFinding {
                key: (*key).to_string(),
                kind: MigrationFindingKind::Renamed,
                message: format!("renamed to {replacement}{suffix}"),
            });
        }
    }
    // `auto_review.enabled` is dropped: block presence means on.
    if let Some(block) = map.get(Value::String("auto_review".to_string())) {
        if block
            .as_mapping()
            .is_some_and(|m| m.contains_key(Value::String("enabled".to_string())))
        {
            findings.push(MigrationFinding {
                key: "auto_review.enabled".to_string(),
                kind: MigrationFindingKind::Removed,
                message: AUTO_REVIEW_ENABLED_REMOVED_MESSAGE.to_string(),
            });
        }
    }
    if let Some(block) = map.get(Value::String("review".to_string())) {
        if block
            .as_mapping()
            .is_some_and(|m| m.contains_key(Value::String("enabled".to_string())))
        {
            findings.push(MigrationFinding {
                key: "review.enabled".to_string(),
                kind: MigrationFindingKind::Removed,
                message: REVIEW_ENABLED_REMOVED_MESSAGE.to_string(),
            });
        }
    }
    findings.sort_by(|a, b| a.key.cmp(&b.key));
    Ok(findings)
}

/// Render findings as a deterministic human checklist.
pub fn format_migration_report(findings: &[MigrationFinding]) -> String {
    if findings.is_empty() {
        return "config: no 3.0 migration issues found".to_string();
    }
    let mut out =
        String::from("config is from Caduceus 2.x and cannot be used by 3.0 — fix these keys:");
    for finding in findings {
        out.push_str(&format!("\n  - {}: {}", finding.key, finding.message));
    }
    out
}
