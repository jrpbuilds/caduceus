//! Per-row views for `caduceus review`: queue entry joined with state and
//! history, plus defensive `result_json` parsing.

use serde::Serialize;

use caduceus::error::CaduceusResult;
use caduceus::review::{
    validate_review_result_v2, ExecutionStatus, PublicationState, ReviewResult, ReviewResultV2,
    ReviewResultV3, ReviewState, Verdict, REVIEW_SCHEMA_VERSION, REVIEW_SCHEMA_VERSION_V2,
    REVIEW_SCHEMA_VERSION_V3,
};
use caduceus::state::review::{ReviewHistoryRow, ReviewQueueEntry, ReviewStore};

use super::matchers::canonical_repo;

/// One per-row view: the queue entry joined with its `(repo, pr)`
/// state row and, for terminal rows, the latest same-generation
/// history row's execution status and verdict (the entry's own run
/// outcome — the per-PR last verdict is only a fallback for entries
/// with no run). The same field set is rendered by
/// the human and JSON paths (`--json` only changes the rendering).
#[derive(Serialize)]
pub(super) struct ReviewRow {
    pub(super) repo: String,
    pub(super) pr: u64,
    pub(super) base_sha: String,
    pub(super) head_sha: String,
    pub(super) merge_base: String,
    pub(super) review_state: String,
    pub(super) run_id: Option<String>,
    pub(super) review_generation: u64,
    pub(super) execution_attempts: u32,
    pub(super) execution_status: Option<String>,
    /// Entry's own run verdict (latest same-generation history row);
    /// falls back to the PR's last verdict only when the entry has
    /// no completed run.
    pub(super) verdict: Option<String>,
    pub(super) last_error: Option<String>,
    pub(super) reviewed_at: Option<String>,
    pub(super) publication_state: String,
    pub(super) publication_attempt_count: u32,
    pub(super) next_publication_attempt: Option<String>,
    /// Publication-terminal sentinel from `ReviewState` (e.g.
    /// `merged`, `closed_unmerged`); distinct from queue `last_error`.
    pub(super) last_publish_error: Option<String>,
}

/// Defensively parsed fields of one history row's `result_json`
/// document. Old schema versions surface as raw
/// `result_json` + a `parse_error`; they are never back-migrated.
#[derive(Serialize)]
pub(super) struct HistorySummary {
    pub(super) run_id: String,
    pub(super) head_sha: String,
    pub(super) review_generation: u64,
    pub(super) completed_at: String,
    pub(super) status: Option<String>,
    pub(super) verdict: Option<String>,
    pub(super) summary: Option<String>,
    pub(super) result_json: String,
    pub(super) parse_error: Option<String>,
}

/// Build the per-row views for the given queue entries.
pub(super) fn rows_for(
    store: &ReviewStore,
    entries: &[&ReviewQueueEntry],
) -> CaduceusResult<Vec<ReviewRow>> {
    entries
        .iter()
        .map(|entry| {
            let state = store.review_state(&entry.target.repository, entry.target.pull_request)?;
            let history = store
                .history_for_pull_request(&entry.target.repository, entry.target.pull_request)?;
            Ok(row_for(entry, state.as_ref(), &history))
        })
        .collect()
}

/// Join one queue entry with its state row and history.
pub(super) fn row_for(
    entry: &ReviewQueueEntry,
    state: Option<&ReviewState>,
    history: &[ReviewHistoryRow],
) -> ReviewRow {
    ReviewRow {
        repo: canonical_repo(&entry.target.repository),
        pr: entry.target.pull_request,
        base_sha: entry.target.base_sha.clone(),
        head_sha: entry.target.head_sha.clone(),
        merge_base: entry.target.merge_base.clone(),
        review_state: entry.phase.as_str().to_string(),
        run_id: entry
            .last_run_id
            .clone()
            .or_else(|| state.and_then(|s| s.last_run_id.clone())),
        review_generation: entry.review_generation,
        execution_attempts: entry.attempts,
        execution_status: derive_execution_status(entry, history),
        verdict: derive_verdict(entry, history, state),
        last_error: entry.last_error.clone(),
        reviewed_at: state
            .and_then(|s| s.last_reviewed_at)
            .map(|t| t.to_rfc3339()),
        publication_state: state
            .map(|s| publication_state_label(s.publication_state).to_string())
            .unwrap_or_else(|| "pending".to_string()),
        publication_attempt_count: state.map(|s| s.publication_attempt_count).unwrap_or(0),
        next_publication_attempt: state
            .and_then(|s| s.next_publish_at)
            .map(|t| t.to_rfc3339()),
        last_publish_error: state.and_then(|s| s.last_publish_error.clone()),
    }
}

/// Execution status is a presentation field, not a stored column: it
/// is derived from the latest same-generation history row's durable
/// `ReviewResult.status` once the run completed. Active and
/// non-terminal rows (no history row for their generation) carry
/// `None`. A `failed` verdict run is still `success` here —
/// `status` describes execution, `verdict` describes the outcome
/// (the two never conflate).
fn derive_execution_status(
    entry: &ReviewQueueEntry,
    history: &[ReviewHistoryRow],
) -> Option<String> {
    latest_same_generation_row(entry, history)
        .and_then(|row| parse_result_document(&row.result_json).0)
}

/// The history row that owns this entry's outcome: the latest (append
/// order) row for the entry's own generation, or `None` while the
/// entry has no completed run. Generation matching implies head-SHA
/// matching: every admission bumps the per-PR generation (a same-SHA
/// re-review replaces the entry under a new one), and a run completes
/// under the claimed entry's own target.
fn latest_same_generation_row<'a>(
    entry: &ReviewQueueEntry,
    history: &'a [ReviewHistoryRow],
) -> Option<&'a ReviewHistoryRow> {
    history
        .iter()
        .rfind(|row| row.review_generation == entry.review_generation)
}

/// Per-entry verdict: an entry that HAS a completed run
/// shows that run's verdict — the latest same-generation history
/// row's `ReviewResult.review.verdict` — never the PR's current
/// verdict, so a superseded FAIL review no longer displays as PASS.
/// When the row's document cannot be read (old schema version,
/// malformed document, or an execution failure with no review
/// payload) the defensive-parse contract surfaces `None`;
/// the PR-level verdict is NOT substituted for a run that exists.
/// Only entries with no same-generation run (queued, in-progress)
/// fall back to the PR-level `ReviewState.last_verdict`.
fn derive_verdict(
    entry: &ReviewQueueEntry,
    history: &[ReviewHistoryRow],
    state: Option<&ReviewState>,
) -> Option<String> {
    match latest_same_generation_row(entry, history) {
        Some(row) => parse_result_document(&row.result_json).1,
        None => state
            .and_then(|s| s.last_verdict)
            .map(|v| verdict_label(v).to_string()),
    }
}

/// Render one history row's `result_json` into the defensively parsed
/// [`HistorySummary`].
pub(super) fn history_summary(row: &ReviewHistoryRow) -> HistorySummary {
    let (status, verdict, summary, parse_error) = parse_result_document(&row.result_json);
    HistorySummary {
        run_id: row.review_run_id.clone(),
        head_sha: row.head_sha.clone(),
        review_generation: row.review_generation,
        completed_at: row.completed_at.to_rfc3339(),
        status,
        verdict,
        summary,
        result_json: row.result_json.clone(),
        parse_error,
    }
}

/// Parse a version-tagged `result_json` document defensively. Never
/// panics and never back-migrates: schema versions other than the
/// current one (and malformed documents) surface as
/// `(None, None, None, Some(parse_error))` with the raw document kept
/// in the caller's `result_json` field.
///
/// Returns `(status, verdict, summary, parse_error)`.
fn parse_result_document(
    json: &str,
) -> (
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
) {
    let value: serde_json::Value = match serde_json::from_str(json) {
        Ok(value) => value,
        Err(err) => return (None, None, None, Some(format!("malformed document: {err}"))),
    };
    let schema_version = value.get("schema_version").and_then(|v| v.as_u64());
    match schema_version {
        Some(version) if version == REVIEW_SCHEMA_VERSION as u64 => {
            match serde_json::from_str::<ReviewResult>(json) {
                Ok(result) => {
                    let status = match result.status {
                        ExecutionStatus::Success => Some("success".to_string()),
                        ExecutionStatus::Failure => Some("failure".to_string()),
                    };
                    let (verdict, summary) = match result.review {
                        Some(review) => (
                            Some(verdict_label(review.verdict).to_string()),
                            Some(review.summary),
                        ),
                        None => (None, None),
                    };
                    (status, verdict, summary, None)
                }
                Err(err) => (
                    None,
                    None,
                    None,
                    Some(format!("schema v{version} parse: {err}")),
                ),
            }
        }
        Some(version) if version == REVIEW_SCHEMA_VERSION_V2 as u64 => {
            match serde_json::from_str::<ReviewResultV2>(json) {
                Ok(result) => {
                    // Validate before rendering (#829 G3): a v2 doc
                    // that deserialises but fails validation (e.g.
                    // success status with no review) surfaces as a
                    // parse error, never as rendered verdict/summary.
                    if let Err(err) = validate_review_result_v2(&result) {
                        return (
                            None,
                            None,
                            None,
                            Some(format!("schema v{version} validation: {err}")),
                        );
                    }
                    let status = match result.status {
                        ExecutionStatus::Success => Some("success".to_string()),
                        ExecutionStatus::Failure => Some("failure".to_string()),
                    };
                    let (verdict, summary) = match result.review {
                        Some(review) => (
                            Some(verdict_label(review.verdict).to_string()),
                            Some(review.summary),
                        ),
                        None => (None, None),
                    };
                    (status, verdict, summary, None)
                }
                Err(err) => (
                    None,
                    None,
                    None,
                    Some(format!("schema v{version} parse: {err}")),
                ),
            }
        }
        Some(version) if version == REVIEW_SCHEMA_VERSION_V3 as u64 => {
            match serde_json::from_str::<ReviewResultV3>(json) {
                Ok(result) => {
                    let status = match result.status {
                        ExecutionStatus::Success => Some("success".to_string()),
                        ExecutionStatus::Failure => Some("failure".to_string()),
                    };
                    let (verdict, summary) = match result.review {
                        Some(review) => (
                            Some(verdict_label(review.verdict).to_string()),
                            Some(review.summary),
                        ),
                        None => (None, None),
                    };
                    (status, verdict, summary, None)
                }
                Err(err) => (
                    None,
                    None,
                    None,
                    Some(format!("schema v{version} parse: {err}")),
                ),
            }
        }
        Some(version) => (
            None,
            None,
            None,
            Some(format!("unsupported schema_version {version}")),
        ),
        None => (None, None, None, Some("missing schema_version".to_string())),
    }
}

/// Stable snake_case verdict label.
fn verdict_label(verdict: Verdict) -> &'static str {
    match verdict {
        Verdict::Pass => "pass",
        Verdict::Fail => "fail",
    }
}

/// Stable snake_case publication-state label.
fn publication_state_label(state: PublicationState) -> &'static str {
    match state {
        PublicationState::Pending => "pending",
        PublicationState::Publishing => "publishing",
        PublicationState::Published => "published",
        PublicationState::FailedRetryable => "failed_retryable",
    }
}

#[cfg(test)]
mod tests {
    use super::parse_result_document;

    #[test]
    fn invalid_v2_document_surfaces_validation_parse_error() {
        // #829 G3 (gen-1 on #984): a v2 document that deserialises
        // but fails validation (success status with no review)
        // surfaces as a parse error at the rows layer, never as
        // rendered verdict/summary. The store rejects such rows
        // earlier (pinned in review_cli_test); this pins the
        // defense-in-depth branch directly.
        let doc = serde_json::json!({
            "schema_version": 2,
            "status": "success",
            "review": null,
            "meta": {
                "engine_version": "test-1",
                "finder_model": null,
                "verifier_model": null,
                "synth_model": null,
                "usage": null,
                "tool_calls": 0,
                "started_at": null,
                "finished_at": null,
                "migrated_from_schema_version": null
            }
        })
        .to_string();
        let (status, verdict, summary, parse_error) = parse_result_document(&doc);
        assert_eq!((status, verdict, summary), (None, None, None));
        let err = parse_error.expect("validation parse error");
        assert!(err.starts_with("schema v2 validation:"), "err: {err}");
    }
}
