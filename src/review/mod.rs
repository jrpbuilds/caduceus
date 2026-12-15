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

pub mod engine;
pub mod finalize;
pub mod packs;
pub mod sticky_comment;

pub use finalize::{
    backoff_delay, claim_for_publication, finalize_review, DueFinalization, FinalizeOutcome,
    EVENT_PUBLISHED, EVENT_PUBLISH_FAILED_RETRYABLE, EVENT_PUBLISH_STARTED,
    EVENT_SKIPPED_PR_CLOSED_UNMERGED, EVENT_SKIPPED_PR_MERGED, EVENT_SUPPRESSED_STALE_GENERATION,
    PUBLISH_ERROR_CLOSED_UNMERGED, PUBLISH_ERROR_MERGED, PUBLISH_ERROR_NO_PUBLISHABLE_RESULT,
    PUBLISH_ERROR_PR_NOT_FOUND, PUBLISH_ERROR_SUPPRESSED_STALE,
};
pub use sticky_comment::{
    find_sticky_comment_by_marker, marker_for_generation, publish, render_sticky_comment,
    MarkerTarget, RenderInput, StickyOutcome, REVIEW_MARKER, STICKY_COMMENT_MAX_BYTES,
    STICKY_MARKER_SEARCH_MAX_PAGES,
};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::infra::error::{CaduceusError, CaduceusResult};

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
/// `base_ref` — storage bound; ref-syntax validation is separate.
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
            last_reviewed_at: None,
            sticky_comment_id: None,
            last_run_id: None,
            review_generation,
            publication_state: PublicationState::Pending,
            publication_attempt_count: 0,
            next_publish_at: None,
            last_publish_error: None,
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
fn required_string(scope: &str, field: &str, value: &str, max: usize) -> CaduceusResult<()> {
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

/// Provider-reported token usage for one run; each figure is
/// present only when the provider reported it.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[serde(rename_all = "snake_case")]
pub struct TokenUsage {
    pub prompt_tokens: Option<u64>,
    pub completion_tokens: Option<u64>,
    pub total_tokens: Option<u64>,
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

/// Parse a v1 or v2 review document into the canonical v2 shape.
/// v1 documents are migrated in memory (see [`migrate_v1_to_v2`]);
/// other versions are rejected with [`REVIEW_SCHEMA_VERSION_V2`]
/// as the supported version, and a document without an integer
/// `schema_version` is a config error.
pub fn parse_review_result_any(json: &str) -> CaduceusResult<ReviewResultV2> {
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
            Ok(migrate_v1_to_v2(v1))
        }
        v if v == u64::from(REVIEW_SCHEMA_VERSION_V2) => {
            let result: ReviewResultV2 = serde_json::from_str(json).map_err(|err| {
                CaduceusError::Config(format!("review result v2: malformed document: {err}"))
            })?;
            validate_review_result_v2(&result)?;
            Ok(result)
        }
        other => Err(CaduceusError::ReviewSchemaVersion {
            found: other.min(u64::from(u32::MAX)) as u32,
            supported: REVIEW_SCHEMA_VERSION_V2,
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
pub const MAX_REPO_PATH_BYTES: usize = 2048;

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
    Ok(())
}
