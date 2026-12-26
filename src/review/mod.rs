//! Auto Review domain model — the typed foundation for the review
//! pipeline (spec `docs/architecture/auto-review.md`).
//!
//! This module owns the review domain's data shapes and their
//! parse-time contracts only. It deliberately contains no I/O, no
//! store, and no execution logic:
//!
//! - [`ReviewTarget`] — immutable review identity
//!   `(repository, PR number, head SHA)` frozen at discovery, plus the
//!   diff context (`base_sha`, `base_ref`, `merge_base`) computed and
//!   persisted at admission.
//! - [`ReviewState`] — per-`(repo, pr)` durable current-state pointer,
//!   including the monotonic `review_generation` publication guard.
//! - [`ReviewResult`] / [`Review`] / [`Finding`] — the per-run worker
//!   result contract. `ReviewResult` is the only review type
//!   carrying `schema_version`: it crosses a process boundary and is
//!   persisted as an opaque version-tagged history blob.
//!
//! Diff semantics: the review scope is always
//! `git diff <merge_base> <head_sha>` — merge-base (three-dot)
//! semantics. Endpoint-to-endpoint `base..head` ranges are prohibited;
//! no helper in this module may format a `..`/`...` range string, and
//! `base_sha` is context, never a diff endpoint.
//!
//! Out of scope here (later issues): migrations, executor
//! targets, CLI.

pub mod check_lane;
pub mod check_lifecycle;
pub mod check_outcome;
pub mod engine;
pub mod finalize;
pub mod gate;
pub mod packs;
pub mod sticky_comment;

pub use check_lifecycle::{
    check_title_for, orphan_disposition, transition, CheckEffect, CheckEvent, CheckFields,
    CheckOutcome, ConclusionMap, ExternalReason,
};
pub use finalize::{
    backoff_delay, claim_for_publication, finalize_review, reconcile_interrupted_publications,
    DueFinalization, FinalizeOutcome, PendingPublication, PublicationReconcileStats,
    EVENT_PUBLISHED, EVENT_PUBLISH_FAILED_RETRYABLE, EVENT_PUBLISH_INTERRUPTED,
    EVENT_PUBLISH_STALE_PENDING, EVENT_PUBLISH_STARTED, EVENT_SKIPPED_PR_CLOSED_UNMERGED,
    EVENT_SKIPPED_PR_MERGED, EVENT_SUPPRESSED_STALE_GENERATION, PUBLISH_ERROR_CLOSED_UNMERGED,
    PUBLISH_ERROR_INTERRUPTED, PUBLISH_ERROR_MERGED, PUBLISH_ERROR_NO_PUBLISHABLE_RESULT,
    PUBLISH_ERROR_PR_NOT_FOUND, PUBLISH_ERROR_SUPPRESSED_STALE, STALE_PENDING_THRESHOLD_SECS,
};
pub use sticky_comment::{
    find_sticky_comment_by_marker, marker_for_generation, notify_marker_for_generation,
    render_spend_block, MarkerTarget, StickyOutcome, REVIEW_MARKER, STICKY_COMMENT_MAX_BYTES,
    STICKY_MARKER_SEARCH_MAX_PAGES,
};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::infra::error::{CaduceusError, CaduceusResult};

/// ASCII-case-insensitive search returning a byte offset into
/// `haystack` itself. Needles here are pure ASCII, and ASCII
/// bytes never occur inside a multibyte UTF-8 sequence, so the
/// returned offset (and offset + needle len) always land on
/// char boundaries. Searching a `to_lowercase()` copy instead
/// would be unsound: lowercasing can change byte lengths
/// (e.g. U+212A → 'k'), shifting offsets into mid-char
/// positions of the original.
pub(crate) fn find_ascii_case_insensitive(haystack: &str, needle: &str) -> Option<usize> {
    let (h, n) = (haystack.as_bytes(), needle.as_bytes());
    if n.is_empty() || h.len() < n.len() {
        return None;
    }
    h.windows(n.len())
        .position(|window| window.eq_ignore_ascii_case(n))
}

/// Schema version of the [`ReviewResult`] document. Bumped on any
/// breaking change to the wire shape. The v1 parser
/// ([`parse_review_result`]) rejects documents carrying any other
/// value; version-aware reading of old history blobs arrives with the
/// store.
pub const REVIEW_SCHEMA_VERSION: u32 = 1;

// Field caps
//
// Caps are byte budgets (UTF-8), matching the byte-budget world of the
// sticky-comment renderer. Tight where the field is
// worker-produced (adversarial surface; rejections burn retry budget
// per the retry rules, so limits are generous enough to never reject a sane
// result), loose where the field is daemon-authored (storage bounds
// only). Content-shape rules beyond length (hex form, ref syntax,
// GitHub naming) belong to the validator.

/// `Review.summary` — mirrors `MAX_SUMMARY_BYTES`
/// (`src/worker/worker_contract.rs`).
pub const MAX_REVIEW_SUMMARY_BYTES: usize = 64 * 1024;
/// Maximum number of findings in one review — mirrors `MAX_ARTIFACTS`.
pub const MAX_FINDINGS: usize = 100;
/// `Finding.title` — mirrors `MAX_PULL_REQUEST_TITLE_CHARS`.
pub const MAX_FINDING_TITLE_BYTES: usize = 256;
/// `Finding.body` — a single finding must not approach the 64 KiB
/// comment budget on its own.
pub const MAX_FINDING_BODY_BYTES: usize = 16 * 1024;
/// `Finding.remediation` — guidance text, shorter than the body.
pub const MAX_FINDING_REMEDIATION_BYTES: usize = 8 * 1024;
/// `Finding.path` — PATH_MAX.
pub const MAX_FINDING_PATH_BYTES: usize = 4096;
/// SHA fields (`head_sha`, `base_sha`, `merge_base`) — fits SHA-1 (40)
/// and SHA-256 (64) hex forms.
pub const MAX_SHA_BYTES: usize = 64;
/// `base_ref` — storage bound; ref syntax is enforced by
/// [`ref_rejection_reason`].
pub const MAX_REF_BYTES: usize = 1024;
/// `RepositoryId.owner` / `.repo` — coarse storage bound; GitHub
/// naming rules are enforced by the validator.
pub const MAX_REPO_COMPONENT_BYTES: usize = 256;
/// `ReviewState.last_run_id` — mirrors `validate_run_id`
/// (`src/worktree/worktree.rs`).
pub const MAX_RUN_ID_BYTES: usize = 64;
/// `ReviewState.last_publish_error` — bounded logging surface;
/// generous to never reject daemon-authored state.
pub const MAX_PUBLISH_ERROR_BYTES: usize = 4096;
/// v2 `FindingV2.id` — daemon fingerprint budget.
pub const MAX_FINDING_ID_BYTES: usize = 64;
/// v2 `FindingV2.source_finder` — finder lane name budget.
pub const MAX_SOURCE_FINDER_BYTES: usize = 64;
/// v2 `FindingV2.symbol` — symbol name budget.
pub const MAX_SYMBOL_BYTES: usize = 256;
/// v2 evidence citations per finding.
pub const MAX_EVIDENCE_ITEMS: usize = 4;
/// v2 `Evidence.snippet` — daemon-served excerpt budget.
pub const MAX_EVIDENCE_SNIPPET_BYTES: usize = 2048;
/// v2 `Repro.detail` — reproduction instructions budget.
pub const MAX_REPRO_DETAIL_BYTES: usize = 4096;
/// v2 `VerifierOutcome.rationale` — verifier explanation budget.
pub const MAX_RATIONALE_BYTES: usize = 2048;
/// v2 `RunMeta.engine_version` — engine identifier budget.
pub const MAX_ENGINE_VERSION_BYTES: usize = 64;
/// v2 `RunMeta` model names — provider model identifier budget.
pub const MAX_MODEL_NAME_BYTES: usize = 128;
/// v3 `RunMetaV3.lane_failures` — entries per run. Lane/cap tuple
/// single-sourced here (§8.2): lane count 3, merged cap 100,
/// [`MAX_FINDINGS`] 100; this budget is validator headroom over
/// the lane count, not a lane-count promise.
pub const MAX_LANE_FAILURES: usize = 8;
/// v3 `LaneFailureRecord.lane` — reuses the source-finder budget.
pub const MAX_LANE_FAILURE_LANE_BYTES: usize = MAX_SOURCE_FINDER_BYTES;
/// v3 `LaneFailureRecord.class` — bounded failure discriminant.
pub const MAX_LANE_FAILURE_CLASS_BYTES: usize = 32;
/// v3 `LaneFailureRecord.message` — scrubbed at write time.
pub const MAX_LANE_FAILURE_MESSAGE_BYTES: usize = 512;
/// v3 `RunMetaV3.degraded_reason` — scrubbed at write time.
pub const MAX_DEGRADED_REASON_BYTES: usize = 512;

// ---------------------------------------------------------------------------
// Identity
// ---------------------------------------------------------------------------

/// GitHub repository identity for the review domain: `(owner, repo)`.
///
/// Deliberately NOT [`crate::github::issue::IssueKey`]: review identity
/// never enters `IssueKey` — a PR review is not an issue,
/// and this type cannot be used as one without the caller explicitly
/// constructing a separate key. Cheap by design: no registry, no I/O,
/// no case normalisation (canonical comparison is a store-layer
/// concern).
#[derive(Clone, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[serde(rename_all = "snake_case")]
pub struct RepositoryId {
    /// Repository owner (user or organisation login).
    pub owner: String,
    /// Repository name.
    pub repo: String,
}

impl RepositoryId {
    /// `owner/repo` display form. No case normalisation — callers that
    /// need canonical comparison normalise at their own layer.
    pub fn full_name(&self) -> String {
        format!("{}/{}", self.owner, self.repo)
    }

    /// Fallback identity hint for paginated GitHub list calls
    /// (CAD-152): `Link: rel="next"` URLs use the numeric
    /// `/repositories/{id}/…` form, which names no owner/repo, so
    /// paginators thread this hint into the transport for
    /// credential resolution. Returns `None` when either part is
    /// empty — a partial identity is never a usable credential
    /// scope and must fall through to the transport's fail-closed
    /// refusal lanes instead.
    pub fn pagination_hint(owner: &str, repo: &str) -> Option<Self> {
        (!owner.is_empty() && !repo.is_empty()).then(|| Self {
            owner: owner.to_string(),
            repo: repo.to_string(),
        })
    }
}

/// Immutable review revision identity, frozen at discovery.
///
/// Identity = `(repository, pull_request, head_sha)`. The head SHA is
/// captured at discovery and never re-resolved; if the PR moves on
/// while a review runs, the next poll admits the new SHA as a new
/// target. `base_sha`, `base_ref`, and `merge_base` are **context**,
/// not identity: base movement with an unchanged head SHA is not a new
/// review.
///
/// Diff rule: review scope is always
/// `git diff <merge_base> <head_sha>`. Never `base..head`.
#[derive(Clone, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[serde(rename_all = "snake_case")]
pub struct ReviewTarget {
    /// Repository the PR lives in.
    pub repository: RepositoryId,
    /// PR number.
    pub pull_request: u64,
    /// Head SHA at discovery — the identity component.
    pub head_sha: String,
    /// Base SHA — context for merge-base computation; never a diff
    /// endpoint.
    pub base_sha: String,
    /// Base ref name — context.
    pub base_ref: String,
    /// Merge base of `base_sha` and `head_sha`, computed once at
    /// admission and persisted here. Frozen context: all
    /// later diff computation and CLI display reuse this value.
    pub merge_base: String,
}

// ---------------------------------------------------------------------------
// Per-PR current state
// ---------------------------------------------------------------------------

/// Publication FSM stage for the sticky PR comment:
/// `Pending → Publishing → Published | FailedRetryable`.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[serde(deny_unknown_fields)]
pub enum PublicationState {
    Pending,
    Publishing,
    Published,
    FailedRetryable,
}

/// Local Check Runs lifecycle stage (Phase 4 PR-A1a; R26). The
/// default (`NeverStarted`) is the pre-field decode: queued-
/// equivalent, distinguished from `Queued` (intent recorded) only
/// where the transition table needs it. `Abandoned` is the
/// terminal-for-lane state (403/422/budget/second-404): the lane
/// abandons this run while sticky publication stays unaffected.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[serde(deny_unknown_fields)]
pub enum CheckState {
    #[default]
    NeverStarted,
    Queued,
    Running,
    Completed,
    Superseded,
    Abandoned,
}

/// GitHub Check Runs conclusion vocabulary (PR-A1a subset).
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[serde(deny_unknown_fields)]
pub enum CheckConclusion {
    Success,
    Failure,
    Neutral,
    Cancelled,
    TimedOut,
}

impl CheckConclusion {
    /// GitHub Check Runs `conclusion` wire string. `skipped` is never
    /// emitted: skipped outcomes map to `neutral` in the lane FSM.
    pub(crate) fn wire(self) -> &'static str {
        match self {
            Self::Success => "success",
            Self::Failure => "failure",
            Self::Neutral => "neutral",
            Self::Cancelled => "cancelled",
            Self::TimedOut => "timed_out",
        }
    }
}

/// Check-lane error taxonomy (PR-A1a FSM input). `Retryable`
/// (429/5xx) and `Transport` share a disposition but keep distinct
/// log/test identity.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[serde(deny_unknown_fields)]
pub enum CheckLaneErrorClass {
    Retryable,
    Unauthorized,
    Forbidden,
    Validation,
    NotFound,
    Transport,
}

/// Per-`(repo, pr)` durable current-state pointer.
///
/// This is a *current pointer*, not history: per-run history is the
/// append-only, per-`review_run_id` store.
///
/// **No execution `attempt_count` here** — the queue entry owns
/// execution attempts; `publication_attempt_count` owns publication
/// retries; a third counter has no consumer.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[serde(rename_all = "snake_case")]
pub struct ReviewState {
    pub repository: RepositoryId,
    pub pull_request: u64,
    /// Head SHA of the last completed (published or suppressed) review.
    pub last_reviewed_head_sha: Option<String>,
    pub last_verdict: Option<Verdict>,
    /// Verdict of the last generation whose sticky was actually
    /// published (set only at publish-terminal save). Unlike
    /// `last_verdict` — the completion observation, already
    /// overwritten with the current verdict before publication —
    /// this still holds the *previous* generation's verdict at
    /// publish time; the hybrid notify gate reads it.
    #[serde(default)]
    pub last_published_verdict: Option<Verdict>,
    pub last_reviewed_at: Option<DateTime<Utc>>,
    /// Authoritative id of the sticky PR comment; marker search is the
    /// fallback.
    pub sticky_comment_id: Option<u64>,
    /// Run id of the most recent review run (opaque daemon string;
    /// 64-byte cap mirrors `validate_run_id`).
    pub last_run_id: Option<String>,
    /// Monotonic per-`(repo, pr)` generation, assigned at admission —
    /// the stale-publication guard: an older generation may
    /// persist its historical result but must never update the PR's
    /// current presentation.
    pub review_generation: u64,
    pub publication_state: PublicationState,
    /// Publication retries — NEVER the worker attempt counter.
    pub publication_attempt_count: u32,
    pub next_publish_at: Option<DateTime<Utc>>,
    pub last_publish_error: Option<String>,
    // --- Check Runs lane (PR-A1a, additive) ---
    // All nine fields are serde-default + skip-at-default: pre-A1a
    // rows decode to `NeverStarted` (queued-equivalent) and
    // untouched rows serialise byte-identical to the pre-A1a shape.
    // The JSON envelope version stays 1 (v9/v11 precedent).
    #[serde(default, skip_serializing_if = "check_state_is_never_started")]
    pub check_state: CheckState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub check_head_sha: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub check_run_id: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub check_review_generation: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub check_conclusion: Option<CheckConclusion>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub check_last_error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub check_last_error_class: Option<CheckLaneErrorClass>,
    #[serde(default, skip_serializing_if = "u32_is_zero")]
    pub check_attempt_count: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub check_next_attempt_at: Option<DateTime<Utc>>,
}

/// `skip_serializing_if` predicate for `ReviewState.check_state`:
/// the default keeps the pre-A1a wire shape.
fn check_state_is_never_started(state: &CheckState) -> bool {
    *state == CheckState::NeverStarted
}

impl ReviewState {
    /// Fresh state for a PR entering the review pipeline: `Pending`
    /// publication, zero counters, no observations yet. 's store
    /// calls this at admission.
    pub fn new(repository: RepositoryId, pull_request: u64, review_generation: u64) -> Self {
        Self {
            repository,
            pull_request,
            last_reviewed_head_sha: None,
            last_verdict: None,
            last_published_verdict: None,
            last_reviewed_at: None,
            sticky_comment_id: None,
            last_run_id: None,
            review_generation,
            publication_state: PublicationState::Pending,
            publication_attempt_count: 0,
            next_publish_at: None,
            last_publish_error: None,
            check_state: CheckState::NeverStarted,
            check_head_sha: None,
            check_run_id: None,
            check_review_generation: None,
            check_conclusion: None,
            check_last_error: None,
            check_last_error_class: None,
            check_attempt_count: 0,
            check_next_attempt_at: None,
        }
    }
}

// ---------------------------------------------------------------------------
// Per-run result contract
// ---------------------------------------------------------------------------

/// Review severity — drives verdict consistency and deterministic
/// renderer consumption order (blocking → warnings → suggestions).
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[serde(deny_unknown_fields)]
pub enum Severity {
    Blocking,
    Warning,
    Suggestion,
}

/// Did the code pass the review? Drives **publication only** — never
/// retry.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[serde(deny_unknown_fields)]
pub enum Verdict {
    Pass,
    Fail,
}

/// Did the review *execute*? Drives **retry** — never publication
///. A failed code review is never `Failure`.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[serde(deny_unknown_fields)]
pub enum ExecutionStatus {
    Success,
    Failure,
}

/// One review finding. Ordering inside `Review.findings` is the
/// persisted order and is load-bearing: byte-identical re-publication
/// depends on it. Nothing in this module sorts findings.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[serde(rename_all = "snake_case")]
pub struct Finding {
    pub severity: Severity,
    pub title: String,
    pub body: String,
    /// Repo-relative file path, when the finding is positional.
    pub path: Option<String>,
    /// 1-based line number within `path`, when positional.
    pub line: Option<u32>,
    pub remediation: Option<String>,
}

/// The review payload of a successful run.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[serde(rename_all = "snake_case")]
pub struct Review {
    pub verdict: Verdict,
    pub summary: String,
    /// Ordered findings; order is preserved verbatim through
    /// serialization (determinism requirement).
    pub findings: Vec<Finding>,
}

/// Per-run structured review result — the canonical,
/// presentation-independent document the worker harness produces and
/// the daemon persists as an opaque version-tagged history blob
///. The PR comment is presentation derived from this; never
/// the reverse.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[serde(rename_all = "snake_case")]
pub struct ReviewResult {
    /// Document schema version; must equal [`REVIEW_SCHEMA_VERSION`].
    pub schema_version: u32,
    /// Did the review execute? Drives retry.
    pub status: ExecutionStatus,
    /// Present iff `status == Success` (the iff-rule itself is
    /// validator; here it is shape + caps only).
    pub review: Option<Review>,
}

// ---------------------------------------------------------------------------
// Parse-time contracts (caps + schema version + non-empty)
// ---------------------------------------------------------------------------

/// Required string: non-empty and at most `max` bytes.
pub(crate) fn required_string(
    scope: &str,
    field: &str,
    value: &str,
    max: usize,
) -> CaduceusResult<()> {
    if value.is_empty() {
        return Err(CaduceusError::Config(format!(
            "{scope}: {field} must not be empty"
        )));
    }
    if value.len() > max {
        return Err(CaduceusError::Config(format!(
            "{scope}: {field} exceeds limit of {max} bytes (got {})",
            value.len()
        )));
    }
    Ok(())
}

/// Optional string: absent is fine; present must be non-empty and
/// within `max` bytes.
fn optional_string(
    scope: &str,
    field: &str,
    value: &Option<String>,
    max: usize,
) -> CaduceusResult<()> {
    match value {
        Some(value) => required_string(scope, field, value, max),
        None => Ok(()),
    }
}

/// Parse and validate a `ReviewResult` document (the v1 parser).
///
/// Strict at every layer: unknown fields rejected by serde, schema
/// version must equal [`REVIEW_SCHEMA_VERSION`], and the full
/// validation — status↔review presence, verdict consistency, caps,
/// path/line semantics — is enforced here.
pub fn parse_review_result(json: &str) -> CaduceusResult<ReviewResult> {
    let result: ReviewResult = serde_json::from_str(json).map_err(|err| {
        CaduceusError::Config(format!("review result: malformed document: {err}"))
    })?;
    if result.schema_version != REVIEW_SCHEMA_VERSION {
        return Err(CaduceusError::ReviewSchemaVersion {
            found: result.schema_version,
            supported: REVIEW_SCHEMA_VERSION,
        });
    }
    validate_review_result(&result)?;
    Ok(result)
}

/// Schema version of the v2 review document (Phase 0.3). Additive
/// alongside v1: production ingress/finalize stay on v1 until the
/// Phase 1.4 engine rewire; [`parse_review_result_any`] bridges.
pub const REVIEW_SCHEMA_VERSION_V2: u32 = 2;

/// Schema version of the v3 review document (Phase 2 §1.4): one
/// bump-or-additive step carrying the verifier-era wire fields.
/// v2 types stay frozen forever — never edited in place;
/// [`parse_review_result_any`] migrates v1/v2 blobs forward in
/// memory and history blobs are never rewritten (R18).
pub const REVIEW_SCHEMA_VERSION_V3: u32 = 3;

/// Finding category (v2). Daemon-assigned taxonomy threaded through
/// the engine lanes; every v2 finding carries one.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[serde(deny_unknown_fields)]
pub enum Category {
    Correctness,
    Security,
    Performance,
    ApiCompat,
    Tests,
    Docs,
    Style,
    Other,
}

/// Fresh-context verifier judgement for one finding (R22).
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[serde(deny_unknown_fields)]
pub enum Verification {
    Confirmed,
    Refuted,
    Uncertain,
}

/// Per-finding gate stratum (v3, §1.6): which regime produced the
/// persisted row. `None` on the wire is the migrated/pre-gate
/// tolerance (regime unknowable post-hoc — never guessed).
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[serde(deny_unknown_fields)]
pub enum GateStratum {
    Gated,
    GateOff,
    StaticExempt,
    VerifierError,
}

/// How a finding claims to be reproducible.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[serde(deny_unknown_fields)]
pub enum ReproKind {
    Test,
    Command,
    Scenario,
    None,
}

/// One daemon-verifiable evidence citation. Snippets are
/// daemon-served text, never model-typed quotes.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[serde(rename_all = "snake_case")]
pub struct Evidence {
    pub path: String,
    pub line_start: u32,
    pub line_end: u32,
    pub snippet: String,
}

/// Reproduction instructions for a finding. `detail` must be
/// non-empty unless `kind` is [`ReproKind::None`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[serde(rename_all = "snake_case")]
pub struct Repro {
    pub kind: ReproKind,
    pub detail: String,
}

/// Per-finding verifier outcome.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[serde(rename_all = "snake_case")]
pub struct VerifierOutcome {
    pub verdict: Verification,
    /// 0..=100.
    pub confidence: u8,
    pub rationale: String,
}

/// Per-finding verifier outcome (v3). `category_agrees` is
/// **required** — `bool` has no neutral value, so a missing field
/// rejects instead of silently reading as agreement or mismatch.
/// Migration from v2 sets it `true` (the challenge did not exist
/// when those rows were persisted).
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[serde(rename_all = "snake_case")]
pub struct VerifierOutcomeV3 {
    pub verdict: Verification,
    /// 0..=100.
    pub confidence: u8,
    pub rationale: String,
    pub category_agrees: bool,
}

/// One v2 finding. `id` is a daemon-computed fingerprint (see
/// [`finding_fingerprint`]); `confidence` is post-gate (0..=100);
/// `legacy` marks in-memory migrations from v1 blobs (R18) and is
/// the only field with a serde default.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[serde(rename_all = "snake_case")]
pub struct FindingV2 {
    pub id: String,
    pub severity: Severity,
    pub category: Category,
    /// Post-gate confidence, 0..=100.
    pub confidence: u8,
    pub title: String,
    pub body: String,
    /// Repo-relative file path, when the finding is positional.
    pub path: Option<String>,
    /// 1-based line within `path`, when positional.
    pub line: Option<u32>,
    /// Inclusive end of the cited span; requires `line`.
    pub line_end: Option<u32>,
    /// Symbol the finding attaches to, when known.
    pub symbol: Option<String>,
    pub evidence: Vec<Evidence>,
    pub repro: Option<Repro>,
    pub remediation: Option<String>,
    /// Finder lane that produced the finding (e.g. `core`).
    pub source_finder: String,
    pub verifier: Option<VerifierOutcome>,
    #[serde(default)]
    pub legacy: bool,
}

/// One v3 finding: the frozen v2 field set plus the verifier-era
/// wire fields. `finder_confidence` is the pre-gate raw confidence
/// (`None` on migrated rows — never backfilled from the post-gate
/// `confidence`); `proposed_severity` is `None` when unchanged
/// from `severity`; `gate` is the gate stratum (`None` =
/// migrated/pre-gate tolerance).
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[serde(rename_all = "snake_case")]
pub struct FindingV3 {
    pub id: String,
    pub severity: Severity,
    pub category: Category,
    /// Post-gate confidence, 0..=100.
    pub confidence: u8,
    pub title: String,
    pub body: String,
    /// Repo-relative file path, when the finding is positional.
    pub path: Option<String>,
    /// 1-based line within `path`, when positional.
    pub line: Option<u32>,
    /// Inclusive end of the cited span; requires `line`.
    pub line_end: Option<u32>,
    /// Symbol the finding attaches to, when known.
    pub symbol: Option<String>,
    pub evidence: Vec<Evidence>,
    pub repro: Option<Repro>,
    pub remediation: Option<String>,
    /// Finder lane that produced the finding (e.g. `core`).
    pub source_finder: String,
    pub verifier: Option<VerifierOutcomeV3>,
    #[serde(default)]
    pub legacy: bool,
    #[serde(default)]
    pub finder_confidence: Option<u8>,
    #[serde(default)]
    pub proposed_severity: Option<Severity>,
    #[serde(default)]
    pub gate: Option<GateStratum>,
}

/// Provider-reported token usage for one run; each figure is
/// present only when the provider reported it.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[serde(rename_all = "snake_case")]
pub struct TokenUsage {
    pub prompt_tokens: Option<u64>,
    pub completion_tokens: Option<u64>,
    pub total_tokens: Option<u64>,
    /// Canonical disjoint legs (CAD-119), derived at the wire
    /// boundary (`extract_usage`) under the OpenAI-wire subset
    /// convention with totals reconciliation. `None` = the
    /// provider did not report the leg — unknown, never assumed
    /// 0. Serde defaults keep pre-USD captures readable.
    #[serde(default)]
    pub input_uncached: Option<u64>,
    #[serde(default)]
    pub cache_read: Option<u64>,
    #[serde(default)]
    pub cache_write: Option<u64>,
    #[serde(default)]
    pub output_visible: Option<u64>,
    #[serde(default)]
    pub reasoning: Option<u64>,
    /// Charged cost as reported by the gateway (post-discount /
    /// credit semantics vary by provider) in integer micro-USD:
    /// telemetry and divergence signal only — never the judging
    /// basis under the fairness rule. T5f decision (#737): the
    /// field is KEPT for that divergence signal and pinned
    /// unread by every judging/pricing path; removal was
    /// rejected because pre-v13 captures carrying the key must
    /// keep deserialising under `deny_unknown_fields`.
    #[serde(default)]
    pub reported_charged_micro_usd: Option<u64>,
    /// Upstream-undiscounted inference cost where the gateway
    /// exposes it (OpenRouter/Experiential `cost_details`), in
    /// integer micro-USD: the rung-1 judging basis.
    #[serde(default)]
    pub upstream_micro_usd: Option<u64>,
    #[serde(default)]
    pub is_byok: Option<bool>,
    /// True when the reported legs account for the reported
    /// total: every leg reported and the derivation
    /// reconciles, or the reported legs alone sum to
    /// `total_tokens` (unreported legs pinned at zero by the
    /// identity; conditional completeness, #738). See
    /// [`legs_incomplete_reason`] for the incomplete causes.
    #[serde(default)]
    pub legs_complete: bool,
    /// Per-response tool-call count as parsed from the wire
    /// (distinct ids after accumulation; T5a). The finder loop
    /// re-stamps it from the consumed response so non-wire
    /// clients (worker/fake) record the same figure. `0` on
    /// manually constructed rows and pre-v13 payloads. The six
    /// T5 fields below all skip serialisation at their default
    /// so the v3 review-result wire shape is unchanged for
    /// older readers (defaults restore them on read).
    #[serde(default, skip_serializing_if = "u32_is_zero")]
    pub tool_calls: u32,
    /// Absent-leg codes stamped at the wire extract seam
    /// (T5d); empty only when every leg was reported and the
    /// reported total reconciles (or no total was reported;
    /// also empty on manually constructed rows). Codes, in
    /// emission order: `input_uncached_absent`,
    /// `cache_read_absent`, `cache_write_absent`,
    /// `output_visible_absent`, `reasoning_absent`,
    /// `legs_sum_mismatch` (which can appear with every leg
    /// present). Non-empty does
    /// NOT imply `legs_complete == false`: under conditional
    /// completeness (#753) a reconciled row names its absent
    /// legs here while the flag reads true — the coarse
    /// cause mirroring the flag is [`legs_incomplete_reason`],
    /// these codes are the per-leg detail. Visibility only —
    /// nothing keys behaviour off this list.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub legs_incomplete_reasons: Vec<String>,
    /// Finder-loop prompt-part byte sizes at send time (T5e
    /// prefix-cache measurement hooks, #745 prerequisite):
    /// prime messages (built once per lane), the history side
    /// (rounds, nudges, tool results as resent after any diet
    /// pass), and the tool-schema payload. Byte counts are a
    /// served-size proxy (content/tool-call bytes, plus any
    /// preserved extra fields), not token counts. `None`
    /// outside the tool loop (verifier/synth/single-pass) and
    /// on pre-v13 payloads.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_prime_bytes: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_history_bytes: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_schema_bytes: Option<u32>,
    /// Whether the diet pass shaped at least one newly
    /// appended tool result on its first pass immediately
    /// before this send (T5e hook; append-only since #745
    /// 2a — already-sent history never rewrites; loop
    /// rounds only).
    #[serde(default, skip_serializing_if = "bool_is_false")]
    pub diet_rewrote_before_send: bool,
    /// HTTP sends attributable to this one `complete()` call
    /// (1 = first-try success; in-client retries and ladder
    /// downgrade resends included; H0-ECHO transport echo,
    /// stamped from the consumed response's carrier fields so
    /// non-wire clients record the same figure). `0` = unstamped
    /// (pre-bump row, aggregate row, fake client, blind `None` —
    /// there is no row to stamp).
    #[serde(default, skip_serializing_if = "u32_is_zero")]
    pub http_attempts: u32,
    /// Cumulative backoff sleep actually slept inside this
    /// `complete()` call (ms). `0` = no retry slept (the
    /// overwhelmingly common case; key absent on the wire).
    #[serde(default, skip_serializing_if = "u64_is_zero")]
    pub retry_sleep_ms: u64,
}

/// `skip_serializing_if` predicates for the T5 `TokenUsage`
/// fields: rows at the default keep the pre-T5 wire shape.
fn u32_is_zero(value: &u32) -> bool {
    *value == 0
}

fn bool_is_false(value: &bool) -> bool {
    !*value
}

fn u64_is_zero(value: &u64) -> bool {
    *value == 0
}

impl TokenUsage {
    /// Stamp one response's H0-ECHO transport echo (HTTP
    /// attempts + retry sleep ms, carried on `ChatResponse`)
    /// onto this usage row. Zero carrier values leave the row
    /// at its unstamped default (key absent on the wire).
    pub fn stamp_transport(&mut self, http_attempts: u32, retry_sleep_ms: u64) {
        self.http_attempts = http_attempts;
        self.retry_sleep_ms = retry_sleep_ms;
    }

    /// Derive the T5d absent-leg codes for this row from its
    /// own leg presence and the total reconciliation, in the
    /// documented emission order. Unconditional (see the
    /// field doc on conditional completeness): pure field
    /// inspection, stamped at extract; tests pin per shape.
    pub fn derive_legs_incomplete_reasons(&self) -> Vec<String> {
        let mut reasons = Vec::new();
        if self.input_uncached.is_none() {
            reasons.push("input_uncached_absent".to_string());
        }
        if self.cache_read.is_none() {
            reasons.push("cache_read_absent".to_string());
        }
        if self.cache_write.is_none() {
            reasons.push("cache_write_absent".to_string());
        }
        if self.output_visible.is_none() {
            reasons.push("output_visible_absent".to_string());
        }
        if self.reasoning.is_none() {
            reasons.push("reasoning_absent".to_string());
        }
        if let Some(total) = self.total_tokens {
            if self.reported_legs_sum() != total {
                reasons.push("legs_sum_mismatch".to_string());
            }
        }
        reasons
    }
}

impl TokenUsage {
    /// Sum of the reported canonical legs (unreported legs
    /// count 0) — the left side of the completeness identity
    /// shared by the extract flag, [`legs_incomplete_reason`],
    /// and the billed-equivalent disclosure (#738).
    pub fn reported_legs_sum(&self) -> u64 {
        self.input_uncached
            .unwrap_or(0)
            .saturating_add(self.cache_read.unwrap_or(0))
            .saturating_add(self.cache_write.unwrap_or(0))
            .saturating_add(self.output_visible.unwrap_or(0))
            .saturating_add(self.reasoning.unwrap_or(0))
    }

    /// True when every canonical leg was reported (`Some`,
    /// including a reported zero).
    pub fn all_legs_reported(&self) -> bool {
        self.input_uncached.is_some()
            && self.cache_read.is_some()
            && self.cache_write.is_some()
            && self.output_visible.is_some()
            && self.reasoning.is_some()
    }
}

/// Why a usage's legs read incomplete (#738): reporting-only
/// classification of the extract outcome, cheaper to carry
/// into captures later (telemetry-gaps T5) than re-deriving
/// from the leg values. `None` from
/// [`legs_incomplete_reason`] means the legs account for the
/// total — the same condition `legs_complete` records at
/// extract time.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LegsIncompleteReason {
    /// A canonical leg was not reported and the reported
    /// legs do not account for the reported total.
    MissingLegs,
    /// Every leg was reported but they do not sum to the
    /// reported total.
    TotalMismatch,
    /// No `total_tokens` witness and not every leg reported:
    /// reconciliation cannot be verified.
    MissingTotal,
}

/// Classify a usage's leg completeness post-extract. Pure
/// function of the reported legs and total; on extract-produced
/// values it agrees with `legs_complete` (pinned in tests).
pub fn legs_incomplete_reason(usage: &TokenUsage) -> Option<LegsIncompleteReason> {
    let any_missing = !usage.all_legs_reported();
    match usage.total_tokens {
        Some(total) if usage.reported_legs_sum() == total => None,
        Some(_) if any_missing => Some(LegsIncompleteReason::MissingLegs),
        Some(_) => Some(LegsIncompleteReason::TotalMismatch),
        None if !any_missing => None,
        None => Some(LegsIncompleteReason::MissingTotal),
    }
}

/// Run provenance: engine/models that ran, provider-reported
/// usage, wall-clock span, and migration provenance for documents
/// produced by [`migrate_v1_to_v2`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[serde(rename_all = "snake_case")]
pub struct RunMeta {
    pub engine_version: String,
    pub finder_model: Option<String>,
    pub verifier_model: Option<String>,
    pub synth_model: Option<String>,
    pub usage: Option<TokenUsage>,
    pub tool_calls: u32,
    pub started_at: Option<DateTime<Utc>>,
    pub finished_at: Option<DateTime<Utc>>,
    pub migrated_from_schema_version: Option<u32>,
}

/// One isolated lane failure (v3, §2.2): bounded lane id, a short
/// failure-class discriminant (writers emit only
/// `terminal`/`infrastructure`/`worker`; the validator accepts
/// any non-empty bounded string so taxonomy growth never forces
/// a schema bump), and a scrubbed message.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[serde(rename_all = "snake_case")]
pub struct LaneFailureRecord {
    pub lane: String,
    pub class: String,
    pub message: String,
}

/// Run provenance (v3): the frozen v2 fields plus rubric/gate
/// provenance, lane failures, the machine-readable degraded
/// reason, and per-field usage denominators. The four usage
/// counts share one unit — `complete()` responses received:
/// `usage_calls_total` counts every response (including the
/// blind, usage-less ones); each `usage_*_n` counts the subset
/// carrying that field. All default to `0` on migrated rows.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[serde(rename_all = "snake_case")]
pub struct RunMetaV3 {
    pub engine_version: String,
    pub finder_model: Option<String>,
    pub verifier_model: Option<String>,
    pub synth_model: Option<String>,
    pub usage: Option<TokenUsage>,
    pub tool_calls: u32,
    pub started_at: Option<DateTime<Utc>>,
    pub finished_at: Option<DateTime<Utc>>,
    pub migrated_from_schema_version: Option<u32>,
    /// Rubric pack version; `None` = unstamped (every pre-2.1
    /// row), never backfilled. First emission lands with the
    /// 2.1 gate PR.
    #[serde(default)]
    pub rubric_version: Option<u32>,
    /// Whether the verifier gate stage was entered (incl.
    /// vacuously over an empty finding set).
    #[serde(default)]
    pub gate_ran: bool,
    #[serde(default)]
    pub lane_failures: Vec<LaneFailureRecord>,
    #[serde(default)]
    pub degraded_reason: Option<String>,
    #[serde(default)]
    pub usage_calls_total: u32,
    #[serde(default)]
    pub usage_prompt_n: u32,
    #[serde(default)]
    pub usage_completion_n: u32,
    #[serde(default)]
    pub usage_total_n: u32,
    /// USD ceiling in force for the run (micro-USD); `0` means
    /// no ceiling was set. Drives the sticky footer spend line.
    #[serde(default)]
    pub usd_ceiling_micro: u64,
    /// Pooled judged spend across finder/verifier/synth stages
    /// (micro-USD), persisted for the footer spend line.
    #[serde(default)]
    pub usd_pooled_micro: u64,
    /// Pooled judged spend by rung: upstream-reported,
    /// computed at standard rates, estimated at standard rates.
    /// Unavailable responses judge $0 and feed no split.
    #[serde(default)]
    pub usd_upstream_micro: u64,
    #[serde(default)]
    pub usd_computed_micro: u64,
    #[serde(default)]
    pub usd_estimated_micro: u64,
    /// Responses judged Unavailable for lack of a rate card
    /// (usage with a token basis, no upstream witness, no
    /// resolvable card), counted so a rateless $0 is marked,
    /// never silent. Absent-usage rows and operator-$0
    /// `Computed` responses never count.
    #[serde(default, skip_serializing_if = "u32_is_zero")]
    pub usd_unavailable_n: u32,
    /// Reporting-only billed-equivalent pooled tokens: legs
    /// weighted at catalogue rate ratios, expressed in
    /// input-rate tokens. `None` when no response could be
    /// converted (no usage or no rate card). Never judged —
    /// no wall, pool, or ceiling reads this figure.
    #[serde(default)]
    pub billed_equiv_tokens: Option<u64>,
    /// Responses whose usage legs were incomplete (or yielded
    /// no billed-equivalent figure), disclosed beside the
    /// figure against `usage_calls_total` in the spend footer.
    #[serde(default)]
    pub billed_equiv_incomplete_n: u32,
    /// Slice B presentation figures (serde-defaulted; `None` =
    /// migrated row, footer omits the line): exact face counted
    /// total across all stage responses.
    #[serde(default)]
    pub counted_face_tokens: Option<u64>,
    /// Leg-weighted total actually charged to pool/walls
    /// (equals `counted_face_tokens` at the reporting stage).
    #[serde(default)]
    pub weighted_charged_tokens: Option<u64>,
    /// Summed cache-read legs over all stage responses.
    #[serde(default)]
    pub cached_read_tokens: u64,
    /// Folded stage responses whose cache-read leg was not
    /// reported (Slice B): the `~` marker on the cached-reads
    /// figure derives from this count, never from the
    /// billed-equivalent incompleteness signal.
    #[serde(default)]
    pub cached_read_incomplete_n: u32,
    /// Leg-weight stage stamp in force for the run
    /// (`reporting` until the paired-replay-gated flip).
    #[serde(default)]
    pub leg_weight_stage: String,
    /// Per-stage token legs (#682): finder lanes pooled /
    /// verifier / synth aggregates stamped at meta build.
    /// Visibility only — `None` = stage absent or no
    /// response reported usage (the spend footer renders
    /// `—`, never zero). Migrated/pre-#682 rows carry
    /// `None`.
    #[serde(default)]
    pub finder_usage: Option<TokenUsage>,
    #[serde(default)]
    pub verifier_usage: Option<TokenUsage>,
    #[serde(default)]
    pub synth_usage: Option<TokenUsage>,
    /// Per-stage judged spend (micro-USD), stamped iff the
    /// stage recorded judged spend; `None` renders `—`
    /// beside a present token leg. Visibility only.
    #[serde(default)]
    pub finder_usd_micro: Option<u64>,
    #[serde(default)]
    pub verifier_usd_micro: Option<u64>,
    #[serde(default)]
    pub synth_usd_micro: Option<u64>,
    /// Per-stage tool-call counts pooled from each stage's
    /// responses; `None` when the stage did not run, any
    /// response was blind, or the row predates this field
    /// (renders `—`, never zero). Visibility only.
    #[serde(default)]
    pub finder_tool_calls: Option<u64>,
    #[serde(default)]
    pub verifier_tool_calls: Option<u64>,
    #[serde(default)]
    pub synth_tool_calls: Option<u64>,
}

/// v2 review payload. `verdict` is the wire copy of
/// [`derive_verdict`]; the validator rejects any document where
/// the two disagree.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[serde(rename_all = "snake_case")]
pub struct ReviewV2 {
    pub verdict: Verdict,
    pub summary: String,
    pub findings: Vec<FindingV2>,
}

/// Per-run v2 result document.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[serde(rename_all = "snake_case")]
pub struct ReviewResultV2 {
    pub schema_version: u32,
    pub status: ExecutionStatus,
    pub review: Option<ReviewV2>,
    pub meta: RunMeta,
}

/// v3 review payload. `verdict` stays the wire copy of
/// [`derive_verdict_v3`]; the validator rejects disagreement.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[serde(rename_all = "snake_case")]
pub struct ReviewV3 {
    pub verdict: Verdict,
    pub summary: String,
    pub findings: Vec<FindingV3>,
}

/// Per-run v3 result document — the canonical shape every
/// current reader produces after [`parse_review_result_any`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[serde(rename_all = "snake_case")]
pub struct ReviewResultV3 {
    pub schema_version: u32,
    pub status: ExecutionStatus,
    pub review: Option<ReviewV3>,
    pub meta: RunMetaV3,
}

/// Derive the publication verdict from v2 findings: `Fail` iff
/// any finding is blocking. Pure severity rule — confidence,
/// verifier outcomes, and legacy provenance never participate;
/// gates upstream decide which findings persist at all.
pub fn derive_verdict(findings: &[FindingV2]) -> Verdict {
    if findings.iter().any(|f| f.severity == Severity::Blocking) {
        Verdict::Fail
    } else {
        Verdict::Pass
    }
}

/// v3 twin of [`derive_verdict`]: identical pure-severity rule
/// over v3 findings. The v2 function stays frozen for the v2
/// validator and migration path.
pub fn derive_verdict_v3(findings: &[FindingV3]) -> Verdict {
    if findings.iter().any(|f| f.severity == Severity::Blocking) {
        Verdict::Fail
    } else {
        Verdict::Pass
    }
}

/// The single provisional derivation (WA-2): a run is provisional
/// iff the gate never ran or any finding persisted gate-off or
/// verifier-error. Migrated-v1 rows are exempt (shipped legacy
/// pin: they never carried the label).
pub fn is_provisional(meta: &RunMetaV3, findings: &[FindingV3]) -> bool {
    if meta.migrated_from_schema_version == Some(REVIEW_SCHEMA_VERSION) {
        return false;
    }
    !meta.gate_ran
        || findings.iter().any(|f| {
            matches!(
                f.gate,
                Some(GateStratum::GateOff) | Some(GateStratum::VerifierError)
            )
        })
}

/// Rubric stratum inferred at read time — never stored on the
/// wire (§8.2). `engine_version` is provenance only and never a
/// stratum input (R-8a widening).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RubricStratum {
    /// Predates packs (migrated v1 findings).
    Legacy,
    /// Unstamped: shipped v0 rows and schema-PR-era gate-off rows.
    Unstamped,
    /// A stamped rubric version.
    Version(u32),
}

/// Infer the rubric stratum from the wire fields: a stamped
/// version wins; otherwise unstamped reads `Legacy` when any
/// finding is `legacy: true` or the run is a migrated v1 run
/// (`migrated_from_schema_version == Some(REVIEW_SCHEMA_VERSION)`
/// — a zero-finding migrated run carries no per-finding flag);
/// otherwise unstamped reads `Unstamped` (v0-equivalent).
pub fn rubric_stratum(meta: &RunMetaV3, findings: &[FindingV3]) -> RubricStratum {
    match meta.rubric_version {
        Some(version) => RubricStratum::Version(version),
        // Migrated-v1 witness at run level: a zero-findings v1
        // run carries no per-finding legacy flag to read.
        None if meta.migrated_from_schema_version == Some(REVIEW_SCHEMA_VERSION)
            || findings.iter().any(|f| f.legacy) =>
        {
            RubricStratum::Legacy
        }
        None => RubricStratum::Unstamped,
    }
}

/// Snake-case wire name for a category (fingerprint material must
/// not depend on the Rust variant spelling).
pub(crate) fn category_wire_name(category: Category) -> &'static str {
    match category {
        Category::Correctness => "correctness",
        Category::Security => "security",
        Category::Performance => "performance",
        Category::ApiCompat => "api_compat",
        Category::Tests => "tests",
        Category::Docs => "docs",
        Category::Style => "style",
        Category::Other => "other",
    }
}

/// Daemon fingerprint for a v2 finding: `f_` plus the first 32 hex
/// chars of sha256 over
/// `category|path|symbol-or-line-bucket|evidence_head`. The line
/// is bucketed by 10 so rebases do not mint new ids; `evidence_head`
/// is whitespace-collapsed and truncated to 120 chars. Repository
/// and head SHA are deliberately excluded — identity here is
/// content, and callers scope by `(repository, head_sha)` upstream.
pub fn finding_fingerprint(
    category: Category,
    path: Option<&str>,
    line: Option<u32>,
    symbol: Option<&str>,
    evidence_head: &str,
) -> String {
    use sha2::{Digest, Sha256};
    let slot = match symbol {
        Some(symbol) if !symbol.trim().is_empty() => symbol.to_string(),
        _ => match line {
            Some(line) => ((line / 10) * 10).to_string(),
            None => "none".to_string(),
        },
    };
    let head: String = evidence_head
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(120)
        .collect();
    let material = format!(
        "{}|{}|{}|{}",
        category_wire_name(category),
        path.unwrap_or(""),
        slot,
        head
    );
    let digest = Sha256::digest(material.as_bytes());
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    format!("f_{}", &hex[..32])
}

/// Migrate a v1 result to v2 in memory (R18): category `Other`,
/// confidence 70, `legacy: true`, `source_finder` `legacy-v1`,
/// fingerprint ids over the title, no verifier/evidence/repro.
/// Nothing is written back; history blobs stay v1.
pub fn migrate_v1_to_v2(v1: ReviewResult) -> ReviewResultV2 {
    let review = v1.review.map(|review| {
        let findings: Vec<FindingV2> = review
            .findings
            .into_iter()
            .map(|finding| {
                let id = finding_fingerprint(
                    Category::Other,
                    finding.path.as_deref(),
                    finding.line,
                    None,
                    &finding.title,
                );
                FindingV2 {
                    id,
                    severity: finding.severity,
                    category: Category::Other,
                    confidence: 70,
                    title: finding.title,
                    body: finding.body,
                    path: finding.path,
                    line: finding.line,
                    line_end: None,
                    symbol: None,
                    evidence: Vec::new(),
                    repro: None,
                    remediation: finding.remediation,
                    source_finder: "legacy-v1".to_string(),
                    verifier: None,
                    legacy: true,
                }
            })
            .collect();
        let verdict = derive_verdict(&findings);
        ReviewV2 {
            verdict,
            summary: review.summary,
            findings,
        }
    });
    ReviewResultV2 {
        schema_version: REVIEW_SCHEMA_VERSION_V2,
        status: v1.status,
        review,
        meta: RunMeta {
            engine_version: "legacy-v1-migration".to_string(),
            finder_model: None,
            verifier_model: None,
            synth_model: None,
            usage: None,
            tool_calls: 0,
            started_at: None,
            finished_at: None,
            migrated_from_schema_version: Some(REVIEW_SCHEMA_VERSION),
        },
    }
}

/// Migrate a validated v2 result to v3 in memory. Every
/// pre-existing field is preserved verbatim; persisted verifier
/// outcomes gain `category_agrees: true` (the challenge did not
/// exist when those rows were written — `false` would fabricate
/// a mismatch that never occurred). New wire fields take their
/// defaults (`None`/`false`/`[]`/`0`) and
/// `migrated_from_schema_version` is preserved untouched, so a
/// v1-origin blob chained through here still reads `Some(1)`.
/// `finder_confidence` is deliberately NOT backfilled from the
/// post-gate `confidence`.
pub fn migrate_v2_to_v3(v2: ReviewResultV2) -> ReviewResultV3 {
    let review = v2.review.map(|review| {
        let findings: Vec<FindingV3> = review
            .findings
            .into_iter()
            .map(|finding| FindingV3 {
                id: finding.id,
                severity: finding.severity,
                category: finding.category,
                confidence: finding.confidence,
                title: finding.title,
                body: finding.body,
                path: finding.path,
                line: finding.line,
                line_end: finding.line_end,
                symbol: finding.symbol,
                evidence: finding.evidence,
                repro: finding.repro,
                remediation: finding.remediation,
                source_finder: finding.source_finder,
                verifier: finding.verifier.map(|verifier| VerifierOutcomeV3 {
                    verdict: verifier.verdict,
                    confidence: verifier.confidence,
                    rationale: verifier.rationale,
                    category_agrees: true,
                }),
                legacy: finding.legacy,
                finder_confidence: None,
                proposed_severity: None,
                gate: None,
            })
            .collect();
        ReviewV3 {
            verdict: review.verdict,
            summary: review.summary,
            findings,
        }
    });
    ReviewResultV3 {
        schema_version: REVIEW_SCHEMA_VERSION_V3,
        status: v2.status,
        review,
        meta: RunMetaV3 {
            engine_version: v2.meta.engine_version,
            finder_model: v2.meta.finder_model,
            verifier_model: v2.meta.verifier_model,
            synth_model: v2.meta.synth_model,
            usage: v2.meta.usage,
            tool_calls: v2.meta.tool_calls,
            started_at: v2.meta.started_at,
            finished_at: v2.meta.finished_at,
            migrated_from_schema_version: v2.meta.migrated_from_schema_version,
            rubric_version: None,
            gate_ran: false,
            lane_failures: Vec::new(),
            degraded_reason: None,
            usage_calls_total: 0,
            usage_prompt_n: 0,
            usage_completion_n: 0,
            usage_total_n: 0,
            usd_ceiling_micro: 0,
            usd_pooled_micro: 0,
            usd_upstream_micro: 0,
            usd_computed_micro: 0,
            usd_estimated_micro: 0,
            usd_unavailable_n: 0,
            billed_equiv_tokens: None,
            billed_equiv_incomplete_n: 0,
            counted_face_tokens: None,
            weighted_charged_tokens: None,
            cached_read_tokens: 0,
            cached_read_incomplete_n: 0,
            leg_weight_stage: String::new(),
            finder_usage: None,
            verifier_usage: None,
            synth_usage: None,
            finder_usd_micro: None,
            verifier_usd_micro: None,
            synth_usd_micro: None,
            finder_tool_calls: None,
            verifier_tool_calls: None,
            synth_tool_calls: None,
        },
    }
}

/// Migrate a v1 result straight to canonical v3 by chaining the
/// frozen v1→v2 step and [`migrate_v2_to_v3`]; the
/// `migrated_from_schema_version` stays `Some(1)` (the original
/// blob version), never overwritten to `Some(2)`.
pub fn migrate_v1_to_v3(v1: ReviewResult) -> ReviewResultV3 {
    migrate_v2_to_v3(migrate_v1_to_v2(v1))
}

/// Full validation for a v2 result: schema version, meta caps and
/// timestamp ordering, the status↔review presence rule, verdict
/// consistency against [`derive_verdict`], per-finding caps, and
/// evidence/repro/verifier shape. Called by
/// [`parse_review_result_any`].
/// Canonical finding-id shape: `f_` plus the first 32 lowercase
/// hex chars of the SHA-256 fingerprint (see
/// [`finding_fingerprint`]).
fn valid_finding_id(id: &str) -> bool {
    let Some(hex) = id.strip_prefix("f_") else {
        return false;
    };
    hex.len() == 32
        && hex
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

pub fn validate_review_result_v2(result: &ReviewResultV2) -> CaduceusResult<()> {
    if result.schema_version != REVIEW_SCHEMA_VERSION_V2 {
        return Err(CaduceusError::Config(format!(
            "review result v2: schema_version must be {REVIEW_SCHEMA_VERSION_V2} (got {})",
            result.schema_version
        )));
    }
    required_string(
        "review result v2",
        "meta.engine_version",
        &result.meta.engine_version,
        MAX_ENGINE_VERSION_BYTES,
    )?;
    optional_string(
        "review result v2",
        "meta.finder_model",
        &result.meta.finder_model,
        MAX_MODEL_NAME_BYTES,
    )?;
    optional_string(
        "review result v2",
        "meta.verifier_model",
        &result.meta.verifier_model,
        MAX_MODEL_NAME_BYTES,
    )?;
    optional_string(
        "review result v2",
        "meta.synth_model",
        &result.meta.synth_model,
        MAX_MODEL_NAME_BYTES,
    )?;
    if let (Some(started), Some(finished)) = (result.meta.started_at, result.meta.finished_at) {
        if finished < started {
            return Err(CaduceusError::Config(
                "review result v2: meta.finished_at precedes meta.started_at".to_string(),
            ));
        }
    }
    match (result.status, &result.review) {
        (ExecutionStatus::Success, None) => {
            return Err(CaduceusError::Config(
                "review result v2: review must be present when status is success".to_string(),
            ));
        }
        (ExecutionStatus::Failure, Some(_)) => {
            return Err(CaduceusError::Config(
                "review result v2: review must be absent when status is failure".to_string(),
            ));
        }
        _ => {}
    }
    let Some(review) = &result.review else {
        return Ok(());
    };
    required_string(
        "review result v2",
        "summary",
        &review.summary,
        MAX_REVIEW_SUMMARY_BYTES,
    )?;
    if review.findings.len() > MAX_FINDINGS {
        return Err(CaduceusError::Config(format!(
            "review result v2: findings exceed limit of {MAX_FINDINGS} entries (got {})",
            review.findings.len()
        )));
    }
    for (idx, finding) in review.findings.iter().enumerate() {
        let scope = format!("review result v2: finding[{idx}]");
        required_string(&scope, "id", &finding.id, MAX_FINDING_ID_BYTES)?;
        if !valid_finding_id(&finding.id) {
            return Err(CaduceusError::Config(format!(
                "{scope}: id must be f_ plus 32 lowercase hex chars (got {:?})",
                finding.id
            )));
        }
        required_string(&scope, "title", &finding.title, MAX_FINDING_TITLE_BYTES)?;
        required_string(&scope, "body", &finding.body, MAX_FINDING_BODY_BYTES)?;
        if finding.confidence > 100 {
            return Err(CaduceusError::Config(format!(
                "{scope}: confidence must be <= 100 (got {})",
                finding.confidence
            )));
        }
        optional_string(&scope, "path", &finding.path, MAX_FINDING_PATH_BYTES)?;
        if let Some(path) = &finding.path {
            if let Some(reason) = path_rejection_reason(path) {
                return Err(CaduceusError::Config(format!("{scope}: {reason}")));
            }
        }
        if finding.line == Some(0) {
            return Err(CaduceusError::Config(format!(
                "{scope}: line must be 1-based (got 0)"
            )));
        }
        if finding.line.is_some() && finding.path.is_none() {
            return Err(CaduceusError::Config(format!(
                "{scope}: line requires a path"
            )));
        }
        if let Some(line_end) = finding.line_end {
            let Some(line) = finding.line else {
                return Err(CaduceusError::Config(format!(
                    "{scope}: line_end requires a line"
                )));
            };
            if line_end < line {
                return Err(CaduceusError::Config(format!(
                    "{scope}: line_end ({line_end}) must be >= line ({line})"
                )));
            }
        }
        optional_string(&scope, "symbol", &finding.symbol, MAX_SYMBOL_BYTES)?;
        if finding.evidence.len() > MAX_EVIDENCE_ITEMS {
            return Err(CaduceusError::Config(format!(
                "{scope}: evidence exceeds limit of {MAX_EVIDENCE_ITEMS} entries (got {})",
                finding.evidence.len()
            )));
        }
        for (ev_idx, evidence) in finding.evidence.iter().enumerate() {
            let ev_scope = format!("{scope}: evidence[{ev_idx}]");
            required_string(&ev_scope, "path", &evidence.path, MAX_FINDING_PATH_BYTES)?;
            if let Some(reason) = path_rejection_reason(&evidence.path) {
                return Err(CaduceusError::Config(format!("{ev_scope}: {reason}")));
            }
            if evidence.line_start == 0 || evidence.line_end < evidence.line_start {
                return Err(CaduceusError::Config(format!(
                    "{ev_scope}: line span must satisfy 1 <= line_start <= line_end (got {}..={})",
                    evidence.line_start, evidence.line_end
                )));
            }
            required_string(
                &ev_scope,
                "snippet",
                &evidence.snippet,
                MAX_EVIDENCE_SNIPPET_BYTES,
            )?;
        }
        if let Some(repro) = &finding.repro {
            if repro.detail.len() > MAX_REPRO_DETAIL_BYTES {
                return Err(CaduceusError::Config(format!(
                    "{scope}: repro.detail exceeds limit of {MAX_REPRO_DETAIL_BYTES} bytes (got {})",
                    repro.detail.len()
                )));
            }
            if repro.kind != ReproKind::None && repro.detail.is_empty() {
                return Err(CaduceusError::Config(format!(
                    "{scope}: repro.detail must not be empty unless kind is none"
                )));
            }
        }
        optional_string(
            &scope,
            "remediation",
            &finding.remediation,
            MAX_FINDING_REMEDIATION_BYTES,
        )?;
        required_string(
            &scope,
            "source_finder",
            &finding.source_finder,
            MAX_SOURCE_FINDER_BYTES,
        )?;
        if let Some(verifier) = &finding.verifier {
            if verifier.confidence > 100 {
                return Err(CaduceusError::Config(format!(
                    "{scope}: verifier confidence must be <= 100 (got {})",
                    verifier.confidence
                )));
            }
            required_string(
                &scope,
                "verifier.rationale",
                &verifier.rationale,
                MAX_RATIONALE_BYTES,
            )?;
        }
    }
    // Verdict consistency, checked after per-finding validity so
    // the first reported failure is the most specific (mirrors v1).
    match (review.verdict, derive_verdict(&review.findings)) {
        (Verdict::Fail, Verdict::Pass) => {
            return Err(CaduceusError::Config(
                "review result v2: verdict fail requires at least one blocking finding".to_string(),
            ));
        }
        (Verdict::Pass, Verdict::Fail) => {
            return Err(CaduceusError::Config(
                "review result v2: verdict pass must not carry blocking findings".to_string(),
            ));
        }
        _ => {}
    }
    Ok(())
}

/// Full validation for a v3 result: the v2 rule set (schema
/// version, meta caps, timestamp ordering, status↔review
/// presence, verdict consistency against [`derive_verdict_v3`],
/// per-finding/evidence/repro/verifier caps) plus the v3 wire
/// rules — rubric version shape, per-field usage denominators,
/// lane-failure caps, and gate-stratum coherence (only when
/// `gate` is `Some`; `None` is the migrated/pre-gate tolerance).
pub fn validate_review_result_v3(result: &ReviewResultV3) -> CaduceusResult<()> {
    if result.schema_version != REVIEW_SCHEMA_VERSION_V3 {
        return Err(CaduceusError::Config(format!(
            "review result v3: schema_version must be {REVIEW_SCHEMA_VERSION_V3} (got {})",
            result.schema_version
        )));
    }
    required_string(
        "review result v3",
        "meta.engine_version",
        &result.meta.engine_version,
        MAX_ENGINE_VERSION_BYTES,
    )?;
    optional_string(
        "review result v3",
        "meta.finder_model",
        &result.meta.finder_model,
        MAX_MODEL_NAME_BYTES,
    )?;
    optional_string(
        "review result v3",
        "meta.verifier_model",
        &result.meta.verifier_model,
        MAX_MODEL_NAME_BYTES,
    )?;
    optional_string(
        "review result v3",
        "meta.synth_model",
        &result.meta.synth_model,
        MAX_MODEL_NAME_BYTES,
    )?;
    if result.meta.rubric_version == Some(0) {
        return Err(CaduceusError::Config(
            "review result v3: meta.rubric_version must be >= 1 when present (got 0)".to_string(),
        ));
    }
    if result.meta.lane_failures.len() > MAX_LANE_FAILURES {
        return Err(CaduceusError::Config(format!(
            "review result v3: meta.lane_failures exceeds limit of {MAX_LANE_FAILURES} entries (got {})",
            result.meta.lane_failures.len()
        )));
    }
    for (idx, failure) in result.meta.lane_failures.iter().enumerate() {
        let scope = format!("review result v3: meta.lane_failures[{idx}]");
        required_string(&scope, "lane", &failure.lane, MAX_LANE_FAILURE_LANE_BYTES)?;
        required_string(
            &scope,
            "class",
            &failure.class,
            MAX_LANE_FAILURE_CLASS_BYTES,
        )?;
        required_string(
            &scope,
            "message",
            &failure.message,
            MAX_LANE_FAILURE_MESSAGE_BYTES,
        )?;
    }
    optional_string(
        "review result v3",
        "meta.degraded_reason",
        &result.meta.degraded_reason,
        MAX_DEGRADED_REASON_BYTES,
    )?;
    // Slice B (#739): the leg-weight stage stamp is a closed
    // set (empty on pre-Slice-B rows, else a
    // LegWeightStage::stamp() value) — anything else is
    // unbounded producer text on an untrusted envelope.
    // Mirrored as literals to keep this validator free of
    // engine imports; legweight pins tie the sets together.
    match result.meta.leg_weight_stage.as_str() {
        "" | "reporting" | "s1-k500" | "s2-k250" | "s3-price" => {}
        stage => {
            return Err(CaduceusError::Config(format!(
                "review result v3: meta.leg_weight_stage must be empty or a known stage stamp (got {} bytes)",
                stage.len()
            )));
        }
    }
    // Blind runs (usage None) report no per-field counts
    // (barkley gen-1 S1, first direction, corrected against
    // the aggregation invariant: usage_calls_total may still
    // be > 0 on a blind gateway — only the three *_n must be
    // zero). The converse (usage Some ⇒ total > 0) is
    // deliberately NOT enforced: migrated v2 rows carry usage
    // with all counts zero and no field distinguishes them
    // from a forged native row, so enforcing it would corrupt
    // migrated history at load. The native writer invariant
    // is pinned at aggregation (T21).
    if result.meta.usage.is_none()
        && (result.meta.usage_prompt_n != 0
            || result.meta.usage_completion_n != 0
            || result.meta.usage_total_n != 0)
    {
        return Err(CaduceusError::Config(
            "review result v3: per-field usage counts must be zero when usage is absent"
                .to_string(),
        ));
    }
    if result.meta.usage_prompt_n > result.meta.usage_calls_total
        || result.meta.usage_completion_n > result.meta.usage_calls_total
        || result.meta.usage_total_n > result.meta.usage_calls_total
    {
        return Err(CaduceusError::Config(format!(
            "review result v3: per-field usage counts must not exceed usage_calls_total ({}; prompt {}, completion {}, total {})",
            result.meta.usage_calls_total,
            result.meta.usage_prompt_n,
            result.meta.usage_completion_n,
            result.meta.usage_total_n,
        )));
    }
    if let (Some(started), Some(finished)) = (result.meta.started_at, result.meta.finished_at) {
        if finished < started {
            return Err(CaduceusError::Config(
                "review result v3: meta.finished_at precedes meta.started_at".to_string(),
            ));
        }
    }
    match (result.status, &result.review) {
        (ExecutionStatus::Success, None) => {
            return Err(CaduceusError::Config(
                "review result v3: review must be present when status is success".to_string(),
            ));
        }
        (ExecutionStatus::Failure, Some(_)) => {
            return Err(CaduceusError::Config(
                "review result v3: review must be absent when status is failure".to_string(),
            ));
        }
        _ => {}
    }
    let Some(review) = &result.review else {
        return Ok(());
    };
    required_string(
        "review result v3",
        "summary",
        &review.summary,
        MAX_REVIEW_SUMMARY_BYTES,
    )?;
    if review.findings.len() > MAX_FINDINGS {
        return Err(CaduceusError::Config(format!(
            "review result v3: findings exceed limit of {MAX_FINDINGS} entries (got {})",
            review.findings.len()
        )));
    }
    for (idx, finding) in review.findings.iter().enumerate() {
        let scope = format!("review result v3: finding[{idx}]");
        required_string(&scope, "id", &finding.id, MAX_FINDING_ID_BYTES)?;
        if !valid_finding_id(&finding.id) {
            return Err(CaduceusError::Config(format!(
                "{scope}: id must be f_ plus 32 lowercase hex chars (got {:?})",
                finding.id
            )));
        }
        required_string(&scope, "title", &finding.title, MAX_FINDING_TITLE_BYTES)?;
        required_string(&scope, "body", &finding.body, MAX_FINDING_BODY_BYTES)?;
        if finding.confidence > 100 {
            return Err(CaduceusError::Config(format!(
                "{scope}: confidence must be <= 100 (got {})",
                finding.confidence
            )));
        }
        if let Some(raw) = finding.finder_confidence {
            if raw > 100 {
                return Err(CaduceusError::Config(format!(
                    "{scope}: finder_confidence must be <= 100 (got {raw})"
                )));
            }
        }
        optional_string(&scope, "path", &finding.path, MAX_FINDING_PATH_BYTES)?;
        if let Some(path) = &finding.path {
            if let Some(reason) = path_rejection_reason(path) {
                return Err(CaduceusError::Config(format!("{scope}: {reason}")));
            }
        }
        if finding.line == Some(0) {
            return Err(CaduceusError::Config(format!(
                "{scope}: line must be 1-based (got 0)"
            )));
        }
        if finding.line.is_some() && finding.path.is_none() {
            return Err(CaduceusError::Config(format!(
                "{scope}: line requires a path"
            )));
        }
        if let Some(line_end) = finding.line_end {
            let Some(line) = finding.line else {
                return Err(CaduceusError::Config(format!(
                    "{scope}: line_end requires a line"
                )));
            };
            if line_end < line {
                return Err(CaduceusError::Config(format!(
                    "{scope}: line_end ({line_end}) must be >= line ({line})"
                )));
            }
        }
        optional_string(&scope, "symbol", &finding.symbol, MAX_SYMBOL_BYTES)?;
        if finding.evidence.len() > MAX_EVIDENCE_ITEMS {
            return Err(CaduceusError::Config(format!(
                "{scope}: evidence exceeds limit of {MAX_EVIDENCE_ITEMS} entries (got {})",
                finding.evidence.len()
            )));
        }
        for (ev_idx, evidence) in finding.evidence.iter().enumerate() {
            let ev_scope = format!("{scope}: evidence[{ev_idx}]");
            required_string(&ev_scope, "path", &evidence.path, MAX_FINDING_PATH_BYTES)?;
            if let Some(reason) = path_rejection_reason(&evidence.path) {
                return Err(CaduceusError::Config(format!("{ev_scope}: {reason}")));
            }
            if evidence.line_start == 0 || evidence.line_end < evidence.line_start {
                return Err(CaduceusError::Config(format!(
                    "{ev_scope}: line span must satisfy 1 <= line_start <= line_end (got {}..={})",
                    evidence.line_start, evidence.line_end
                )));
            }
            required_string(
                &ev_scope,
                "snippet",
                &evidence.snippet,
                MAX_EVIDENCE_SNIPPET_BYTES,
            )?;
        }
        if let Some(repro) = &finding.repro {
            if repro.detail.len() > MAX_REPRO_DETAIL_BYTES {
                return Err(CaduceusError::Config(format!(
                    "{scope}: repro.detail exceeds limit of {MAX_REPRO_DETAIL_BYTES} bytes (got {})",
                    repro.detail.len()
                )));
            }
            if repro.kind != ReproKind::None && repro.detail.is_empty() {
                return Err(CaduceusError::Config(format!(
                    "{scope}: repro.detail must not be empty unless kind is none"
                )));
            }
        }
        optional_string(
            &scope,
            "remediation",
            &finding.remediation,
            MAX_FINDING_REMEDIATION_BYTES,
        )?;
        required_string(
            &scope,
            "source_finder",
            &finding.source_finder,
            MAX_SOURCE_FINDER_BYTES,
        )?;
        if let Some(verifier) = &finding.verifier {
            if verifier.confidence > 100 {
                return Err(CaduceusError::Config(format!(
                    "{scope}: verifier confidence must be <= 100 (got {})",
                    verifier.confidence
                )));
            }
            required_string(
                &scope,
                "verifier.rationale",
                &verifier.rationale,
                MAX_RATIONALE_BYTES,
            )?;
            if !verifier.category_agrees && finding.severity == Severity::Blocking {
                return Err(CaduceusError::Config(format!(
                    "{scope}: category_agrees false caps severity below blocking"
                )));
            }
        }
        // Gate-stratum coherence (WA-6), only when stamped.
        match finding.gate {
            Some(GateStratum::Gated) => {
                // Run-level cross-check (barkley gen-1 S2): a
                // gated stamp is only meaningful when the gate
                // stage ran for this run.
                if !result.meta.gate_ran {
                    return Err(CaduceusError::Config(format!(
                        "{scope}: gate gated requires meta.gate_ran"
                    )));
                }
                let Some(verifier) = &finding.verifier else {
                    return Err(CaduceusError::Config(format!(
                        "{scope}: gate gated requires a verifier outcome"
                    )));
                };
                if verifier.verdict == Verification::Refuted {
                    return Err(CaduceusError::Config(format!(
                        "{scope}: gate gated must not persist a refuted verdict"
                    )));
                }
                if finding.confidence < 40 {
                    return Err(CaduceusError::Config(format!(
                        "{scope}: gate gated requires confidence >= 40 (got {})",
                        finding.confidence
                    )));
                }
            }
            Some(GateStratum::GateOff) => {
                if finding.verifier.is_some() {
                    return Err(CaduceusError::Config(format!(
                        "{scope}: gate gate_off must not carry a verifier outcome"
                    )));
                }
            }
            Some(GateStratum::StaticExempt) => {
                if finding.verifier.is_some() {
                    return Err(CaduceusError::Config(format!(
                        "{scope}: gate static_exempt must not carry a verifier outcome"
                    )));
                }
                if !finding.source_finder.starts_with("static:") {
                    return Err(CaduceusError::Config(format!(
                        "{scope}: gate static_exempt requires a static: source_finder"
                    )));
                }
            }
            Some(GateStratum::VerifierError) => {
                if finding.verifier.is_some() {
                    return Err(CaduceusError::Config(format!(
                        "{scope}: gate verifier_error must not carry a verifier outcome"
                    )));
                }
                if finding.severity == Severity::Blocking {
                    return Err(CaduceusError::Config(format!(
                        "{scope}: gate verifier_error requires severity below blocking"
                    )));
                }
            }
            None => {}
        }
    }
    // Verdict consistency, checked after per-finding validity so
    // the first reported failure is the most specific (mirrors v2).
    match (review.verdict, derive_verdict_v3(&review.findings)) {
        (Verdict::Fail, Verdict::Pass) => {
            return Err(CaduceusError::Config(
                "review result v3: verdict fail requires at least one blocking finding".to_string(),
            ));
        }
        (Verdict::Pass, Verdict::Fail) => {
            return Err(CaduceusError::Config(
                "review result v3: verdict pass must not carry blocking findings".to_string(),
            ));
        }
        _ => {}
    }
    Ok(())
}

/// Parse a v1, v2, or v3 review document into the canonical v3
/// shape. v1/v2 documents are validated under their frozen
/// contracts first, then migrated in memory (see
/// [`migrate_v1_to_v3`] / [`migrate_v2_to_v3`]); other versions
/// are rejected with [`REVIEW_SCHEMA_VERSION_V3`] as the
/// supported version, and a document without an integer
/// `schema_version` is a config error.
pub fn parse_review_result_any(json: &str) -> CaduceusResult<ReviewResultV3> {
    let peek: serde_json::Value = serde_json::from_str(json).map_err(|err| {
        CaduceusError::Config(format!("review result: malformed document: {err}"))
    })?;
    let Some(version) = peek
        .get("schema_version")
        .and_then(serde_json::Value::as_u64)
    else {
        return Err(CaduceusError::Config(
            "review result: missing integer schema_version".to_string(),
        ));
    };
    match version {
        v if v == u64::from(REVIEW_SCHEMA_VERSION) => {
            let v1 = parse_review_result(json)?;
            Ok(migrate_v1_to_v3(v1))
        }
        v if v == u64::from(REVIEW_SCHEMA_VERSION_V2) => {
            let result: ReviewResultV2 = serde_json::from_str(json).map_err(|err| {
                CaduceusError::Config(format!("review result v2: malformed document: {err}"))
            })?;
            validate_review_result_v2(&result)?;
            Ok(migrate_v2_to_v3(result))
        }
        v if v == u64::from(REVIEW_SCHEMA_VERSION_V3) => {
            let result: ReviewResultV3 = serde_json::from_str(json).map_err(|err| {
                CaduceusError::Config(format!("review result v3: malformed document: {err}"))
            })?;
            validate_review_result_v3(&result)?;
            Ok(result)
        }
        other => Err(CaduceusError::ReviewSchemaVersion {
            found: other.min(u64::from(u32::MAX)) as u32,
            supported: REVIEW_SCHEMA_VERSION_V3,
        }),
    }
}

/// Would a document with this `schema_version` be accepted by the
/// v1 parser ([`parse_review_result`])? Plumbing for the
/// worker-result layer (this does not replace the full validator).
pub fn review_schema_version_supported(v: u32) -> bool {
    v == REVIEW_SCHEMA_VERSION
}

/// Full validation for a [`ReviewResult`]: the
/// status↔review presence rule, verdict consistency against the
/// blocking-finding count, field caps, and path/line semantics.
/// Called by [`parse_review_result`] and by the history loader
/// (`state::review`); the worker ingress
/// (`worker::parse_review_result_file`) composes it for the
/// execution-failure classification.
pub fn validate_review_result(result: &ReviewResult) -> CaduceusResult<()> {
    // Presence rule: review is present iff status Success.
    match (result.status, &result.review) {
        (ExecutionStatus::Success, None) => {
            return Err(CaduceusError::Config(
                "review result: review must be present when status is success".to_string(),
            ));
        }
        (ExecutionStatus::Failure, Some(_)) => {
            return Err(CaduceusError::Config(
                "review result: review must be absent when status is failure".to_string(),
            ));
        }
        _ => {}
    }
    let Some(review) = &result.review else {
        return Ok(());
    };
    required_string(
        "review result",
        "summary",
        &review.summary,
        MAX_REVIEW_SUMMARY_BYTES,
    )?;
    if review.findings.len() > MAX_FINDINGS {
        return Err(CaduceusError::Config(format!(
            "review result: findings exceed limit of {MAX_FINDINGS} entries (got {})",
            review.findings.len()
        )));
    }
    for (idx, finding) in review.findings.iter().enumerate() {
        let scope = format!("review result: finding[{idx}]");
        required_string(&scope, "title", &finding.title, MAX_FINDING_TITLE_BYTES)?;
        required_string(&scope, "body", &finding.body, MAX_FINDING_BODY_BYTES)?;
        optional_string(&scope, "path", &finding.path, MAX_FINDING_PATH_BYTES)?;
        optional_string(
            &scope,
            "remediation",
            &finding.remediation,
            MAX_FINDING_REMEDIATION_BYTES,
        )?;
        if let Some(path) = &finding.path {
            if let Some(reason) = path_rejection_reason(path) {
                return Err(CaduceusError::Config(format!("{scope}: {reason}")));
            }
        }
        if finding.line == Some(0) {
            return Err(CaduceusError::Config(format!(
                "{scope}: line must be 1-based (got 0)"
            )));
        }
        if finding.line.is_some() && finding.path.is_none() {
            return Err(CaduceusError::Config(format!(
                "{scope}: line requires a path"
            )));
        }
    }
    // Verdict consistency, checked after per-finding
    // validity so the first reported failure is the most specific.
    let blocking = review
        .findings
        .iter()
        .filter(|f| f.severity == Severity::Blocking)
        .count();
    match (review.verdict, blocking) {
        (Verdict::Fail, 0) => {
            return Err(CaduceusError::Config(
                "review result: verdict fail requires at least one blocking finding".to_string(),
            ));
        }
        (Verdict::Pass, n) if n > 0 => {
            return Err(CaduceusError::Config(format!(
                "review result: verdict pass must not carry blocking findings ({n} blocking)"
            )));
        }
        _ => {}
    }
    Ok(())
}

/// Why a `Finding.path` is malformed: repo-relative means no
/// leading `/`, no `..` component, and no control characters (NUL,
/// newlines, tabs — `char::is_control` covers them all).
/// Maximum byte length of a repo-relative path (Phase 1 §1.3
/// RepoTools boundary; the same authority now backs finding
/// validation).
pub const MAX_REPO_PATH_BYTES: usize = 4096;

pub(crate) fn path_rejection_reason(path: &str) -> Option<&'static str> {
    if path.is_empty() {
        return Some("path must not be empty");
    }
    if path.len() > MAX_REPO_PATH_BYTES {
        return Some("path exceeds the maximum length");
    }
    if path.starts_with('/') {
        return Some("path must be repo-relative (no leading '/')");
    }
    if path.contains('\\') {
        return Some("path must not contain backslash separators");
    }
    if path == ".git" || path.starts_with(".git/") {
        return Some("path must not reference '.git'");
    }
    if path.split('/').any(|component| component.is_empty()) {
        return Some("path must not contain empty components");
    }
    if path.split('/').any(|component| component == "..") {
        return Some("path must not contain '..' components");
    }
    if path
        .split('/')
        .any(|component| component == "." || component.starts_with('-'))
    {
        return Some("path components must not be '.' or start with '-'");
    }
    if path.chars().any(|c| c.is_control()) {
        return Some("path contains control characters");
    }
    None
}

/// Why a branch or ref name is not safe to hand to git as a
/// positional argument. `git fetch` keeps parsing options after the
/// repository positional, so a leading `-` reaches the option
/// parser (`--upload-pack=<cmd>` executes); the rest are the
/// `git check-ref-format` rules. Valid branch names (`main`,
/// `release/3.0`, `feature/a-b_c`) and full refs pass.
pub fn ref_rejection_reason(name: &str) -> Option<&'static str> {
    if name.is_empty() {
        return Some("ref must not be empty");
    }
    if name.starts_with('-') {
        return Some("ref must not start with '-'");
    }
    if name.ends_with('/') || name.ends_with('.') {
        return Some("ref must not end with '/' or '.'");
    }
    if name.contains("..") || name.contains("@{") || name == "@" {
        return Some("ref must not contain '..', '@{', or be '@'");
    }
    if name.chars().any(|c| {
        c.is_control() || c.is_whitespace() || matches!(c, '\\' | '~' | '^' | ':' | '?' | '*' | '[')
    }) {
        return Some("ref contains whitespace, control, or git-reserved characters");
    }
    if name
        .split('/')
        .any(|part| part.is_empty() || part.starts_with('.') || part.ends_with(".lock"))
    {
        return Some("ref components must not be empty, start with '.', or end with '.lock'");
    }
    None
}

/// Why an object id is not safe to hand to git positionally. Every
/// producer (GitHub payloads, `rev-parse` output) carries a full
/// hex object id, so abbreviated or non-hex names are rejected
/// outright rather than left for git to resolve.
pub fn sha_rejection_reason(sha: &str) -> Option<&'static str> {
    let full_hex = matches!(sha.len(), 40 | 64) && sha.bytes().all(|byte| byte.is_ascii_hexdigit());
    if full_hex {
        None
    } else {
        Some("sha must be 40 or 64 hex digits")
    }
}

/// Cap validation for a [`ReviewTarget`] (the store calls this on
/// load).
pub fn validate_review_target(target: &ReviewTarget) -> CaduceusResult<()> {
    required_string(
        "review target",
        "repository.owner",
        &target.repository.owner,
        MAX_REPO_COMPONENT_BYTES,
    )?;
    required_string(
        "review target",
        "repository.repo",
        &target.repository.repo,
        MAX_REPO_COMPONENT_BYTES,
    )?;
    required_string("review target", "head_sha", &target.head_sha, MAX_SHA_BYTES)?;
    required_string("review target", "base_sha", &target.base_sha, MAX_SHA_BYTES)?;
    required_string("review target", "base_ref", &target.base_ref, MAX_REF_BYTES)?;
    // `base_ref` becomes a `git fetch` refspec; the storage cap
    // above does not constrain its syntax.
    if let Some(reason) = ref_rejection_reason(&target.base_ref) {
        return Err(CaduceusError::Config(format!(
            "review target: base_ref rejected: {reason}"
        )));
    }
    required_string(
        "review target",
        "merge_base",
        &target.merge_base,
        MAX_SHA_BYTES,
    )?;
    Ok(())
}

/// Cap validation for a [`ReviewState`] (the store calls this on
/// load).
pub fn validate_review_state(state: &ReviewState) -> CaduceusResult<()> {
    required_string(
        "review state",
        "repository.owner",
        &state.repository.owner,
        MAX_REPO_COMPONENT_BYTES,
    )?;
    required_string(
        "review state",
        "repository.repo",
        &state.repository.repo,
        MAX_REPO_COMPONENT_BYTES,
    )?;
    optional_string(
        "review state",
        "last_reviewed_head_sha",
        &state.last_reviewed_head_sha,
        MAX_SHA_BYTES,
    )?;
    optional_string(
        "review state",
        "last_run_id",
        &state.last_run_id,
        MAX_RUN_ID_BYTES,
    )?;
    optional_string(
        "review state",
        "last_publish_error",
        &state.last_publish_error,
        MAX_PUBLISH_ERROR_BYTES,
    )?;
    optional_string(
        "review state",
        "check_head_sha",
        &state.check_head_sha,
        MAX_SHA_BYTES,
    )?;
    optional_string(
        "review state",
        "check_last_error",
        &state.check_last_error,
        MAX_PUBLISH_ERROR_BYTES,
    )?;
    if state.check_run_id == Some(0) {
        return Err(CaduceusError::Config(
            "review state: check_run_id must be positive when present".to_string(),
        ));
    }
    // Cross-field check-lane guards (PR-A1a): a running check must
    // carry its run id; a completed check must carry its
    // conclusion; a head binding is required wherever a run could
    // be listed/adopted; a conclusion only persists on terminal
    // rows (Superseded keeps it for readback).
    if state.check_state == CheckState::Running && state.check_run_id.is_none() {
        return Err(CaduceusError::Config(
            "review state: check_state running requires check_run_id".to_string(),
        ));
    }
    if state.check_state == CheckState::Completed && state.check_conclusion.is_none() {
        return Err(CaduceusError::Config(
            "review state: check_state completed requires check_conclusion".to_string(),
        ));
    }
    let head_required = matches!(state.check_state, CheckState::Queued | CheckState::Running)
        || state.check_run_id.is_some();
    if head_required && state.check_head_sha.is_none() {
        return Err(CaduceusError::Config(
            "review state: check_head_sha required for queued/running checks and bound runs"
                .to_string(),
        ));
    }
    if state.check_conclusion.is_some()
        && !matches!(
            state.check_state,
            CheckState::Completed | CheckState::Superseded
        )
    {
        return Err(CaduceusError::Config(
            "review state: check_conclusion requires completed or superseded check_state"
                .to_string(),
        ));
    }
    Ok(())
}
