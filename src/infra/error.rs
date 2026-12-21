//! Typed error hierarchy for the daemon.
//!
//! [`CaduceusError`] is the canonical cross-cutting error type;
//! [`VoiceError`] (in `format`) stays separate so the voice
//! validator can fail before any API mutation, with a precise
//! reason. Invariant: no resolved token in any string field —
//! `Debug` scrubs via [`scrub`], but `Display` renders fields
//! verbatim, so callers must pre-scrub before constructing.

use std::path::PathBuf;
mod format;
mod redact;
pub use self::format::{store_version_guidance, VoiceError};
pub use self::redact::{redact_registered_values, register_secret_value, scrub};

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReadinessFailure {
    pub check: String,
    pub detail: String,
    pub remediation: String,
}

/// All Caduceus errors. The variant set is normative: add errors via
/// constructors, never panic on external data. See the module header
/// for the scrub-before-constructing invariant.
#[derive(thiserror::Error)]
pub enum CaduceusError {
    #[error("caduceus configuration error: {0}")]
    Config(String),

    /// A Hermes-shaped config file without a `caduceus:` section.
    /// Typed signal replacing the former substring-matched
    /// `Config` messages: the load walks match on this variant to
    /// fall through to the standalone candidate. Display keeps
    /// the `caduceus configuration error: ` prefix byte-identically.
    #[error("caduceus configuration error: Hermes config at {path} has no 'caduceus:' section")]
    ConfigMissingSection { path: String },

    #[error(transparent)]
    Io(#[from] std::io::Error),

    #[error(transparent)]
    Json(#[from] serde_json::Error),

    #[error(transparent)]
    Yaml(#[from] serde_yaml::Error),

    #[error(transparent)]
    Http(#[from] reqwest::Error),

    /// `operation` is a short stable label; `stderr` must already be redacted by the caller.
    #[error("git {operation} failed: {stderr}")]
    Git {
        operation: &'static str,
        stderr: String,
    },

    /// A PR head SHA is unavailable in both the remote and the local
    /// mirror (force-push + GC between discovery and execution). The
    /// review is self-resolving — the successor SHA is admitted by the
    /// next poll. Distinct skip route, not NeedsAttention.
    #[error("head SHA unavailable: {sha}")]
    HeadShaUnavailable { sha: String },

    /// A PR review target is gone from the remote before execution
    /// (fourth route): the PR fetch 404'd (`pr_not_found`),
    /// the PR was closed without merge (`closed_unmerged`), or the
    /// PR merged (`merged`) between admission and claim. Quiet skip
    /// route, not NeedsAttention, not retry — the condition is
    /// self-resolving or permanently moot.
    #[error("review target gone: {reason}")]
    ReviewGone { reason: String },

    #[error("GitHub API status {status}: {message}")]
    GitHubApi { status: u16, message: String },

    /// `reset_at` is seconds-until-reset; `remaining` is budget left;
    /// `limit` is the per-window cap (`None` when the API omits it).
    #[error("GitHub rate limited; reset in {reset_at}s (remaining {remaining}/{limit:?})")]
    RateLimited {
        reset_at: u64,
        remaining: u32,
        limit: Option<u32>,
    },

    /// Reason string (e.g. `"gh not found"`); never the token itself.
    #[error("failed to resolve a GitHub token: {0}")]
    TokenResolution(String),

    /// `stderr` must already be redacted by the caller.
    #[error("worker supervision failure during {context}: {stderr}")]
    Worker {
        context: &'static str,
        stderr: String,
    },

    #[error("worktree {context} failure: {stderr}")]
    Worktree {
        context: &'static str,
        stderr: String,
    },

    #[error("queue {context} failure: {stderr}")]
    Queue {
        context: &'static str,
        stderr: String,
    },

    /// `stderr` must already be redacted by the caller.
    #[error("push {context} failure: {stderr}")]
    Push {
        context: &'static str,
        stderr: String,
    },

    /// Non-ancestor remote ref under the daemon branch name: the push is
    /// rejected without `--force`; the operator reconciles manually.
    #[error("push collision on {branch}: remote {remote_oid}, local {local_oid}")]
    PushCollision {
        branch: String,
        remote_oid: String,
        local_oid: String,
    },

    /// Corrupt state file. Never auto-delete: the daemon preserves it
    /// verbatim for operator quarantine/inspection.
    #[error("corrupt state file at {}: {message}", path.display())]
    StateCorrupt { path: PathBuf, message: String },

    /// Store version this daemon does not know; startup hard-fails. Distinct
    /// from `StateCorrupt`: the data may be valid for a newer/older daemon.
    #[error(
        "store version unsupported: {backend} store at {path} has version {found}; this daemon supports up to {supported}. {guidance}"
    )]
    StoreVersionUnsupported {
        backend: &'static str,
        path: PathBuf,
        found: i64,
        supported: i64,
        guidance: String,
    },

    /// Worker-result `schema_version` this daemon does not know; classified as
    /// an execution failure, unlike `StoreVersionUnsupported` (store-open).
    #[error(
        "review result: schema_version {found} is not supported (this daemon accepts {supported})"
    )]
    ReviewSchemaVersion { found: u32, supported: u32 },

    /// Read-only review contract violated (tracked files modified, or a
    /// control file failed its pre/post integrity check). Terminal: retry
    /// cannot fix it — routes to NeedsAttention, retry budget not burned.
    #[error("review mutation violation at {worktree_path}: {detail}")]
    ReviewSourceMutation {
        worktree_path: PathBuf,
        detail: String,
    },

    #[error("reconciliation failed for {stage}: {details}")]
    ReconciliationFailed { stage: String, details: String },

    /// Conflicting remote marker; routes to `NeedsAttention` for operator resolution.
    #[error("conflicting remote marker for {stage}: expected {expected}, found {actual}")]
    ConflictingMarker {
        stage: String,
        expected: String,
        actual: String,
    },

    #[error("scheduler leadership contended: {context}: {stderr}")]
    LeadershipContended {
        context: &'static str,
        stderr: String,
    },

    /// Lease not held, expired, or not owned by the caller.
    #[error("lease {context} failure: {stderr}")]
    LeaseStale {
        context: &'static str,
        stderr: String,
    },

    /// Mutation with a fencing token below the lease's current token: a
    /// recovered prior holder with a stale cached token. Carries both tokens.
    #[error(
        "fencing token regression for {issue_key}: stale token \
         {stale_token} < current token {current_token}"
    )]
    FencingTokenRegression {
        issue_key: String,
        stale_token: u64,
        current_token: u64,
    },

    #[error("operation cancelled")]
    Cancelled,

    /// Publication refused. `source` drives classification/exit/retry unchanged;
    /// `capture` content never renders — only its presence (see `format`).
    #[error("review did not publish")]
    NoPublish {
        capture: Option<Box<crate::review::engine::capture::CaptureRecord>>,
        source: Box<CaduceusError>,
    },

    /// Depths surfaced so the caller can choose immediate retry vs `NeedsAttention`.
    #[error("pool saturated: {current_depth}/{max_depth} permits held")]
    PoolSaturated { current_depth: u32, max_depth: u32 },

    /// Exclusion lock held by another admission for the same repo; treat as transient.
    #[error("repository exclusion held: {repo_key}")]
    RepositoryExclusionHeld { repo_key: String },

    /// Drain timed out; the listed runs had their leases cancelled.
    #[error("drain timed out for run(s): {timed_out_run_ids:?}")]
    DrainTimeout { timed_out_run_ids: Vec<String> },

    /// `retry_after` is seconds until the circuit transitions to half-open for a probe.
    #[error("circuit open for {scope}:{scope_id}, retry after {retry_after}s (probe_in_flight={probe_in_flight})")]
    CircuitOpen {
        scope: &'static str,
        scope_id: String,
        retry_after: i64,
        probe_in_flight: bool,
    },

    /// Circuit open past the max degraded age; work routes to `NeedsAttention`.
    #[error("max degraded age exceeded for {scope}:{scope_id}, opened at {opened_at}")]
    MaxDegradedAgeExceeded {
        scope: &'static str,
        scope_id: String,
        opened_at: i64,
    },

    /// Symlinked storage root/subdirectory: refused to prevent TOCTOU escapes.
    #[error("storage root is a symlink: {}", path.display())]
    SymlinkedStorageRoot { path: PathBuf },

    /// Prior failed attempt left a worktree at this path; never reused.
    #[error(
        "reuse of failed worktree {run_id} at {}: last state {last_state}",
        worktree_path.display()
    )]
    WorktreeReuseAfterFailure {
        run_id: String,
        worktree_path: PathBuf,
        last_state: String,
    },

    #[error(
        "mode not preserved at {}: expected {expected:o}, observed {observed:o}",
        path.display()
    )]
    ModeNotPreserved {
        path: PathBuf,
        expected: u32,
        observed: u32,
    },

    #[error("OCI CLI not found: {cli}")]
    OciCliNotFound { cli: String },

    #[error("OCI engine unavailable: {detail}")]
    OciEngineUnavailable { detail: String },

    #[error("OCI CLI version mismatch: {detail}")]
    OciMismatchedCliVersion { detail: String },

    #[error("OCI pull failed for {image}: {stderr}")]
    OciPullFailed { image: String, stderr: String },

    #[error("OCI create failed: {context}: {stderr}")]
    OciCreateFailed {
        context: &'static str,
        stderr: String,
    },

    #[error("OCI start failed: {context}: {stderr}")]
    OciStartFailed {
        context: &'static str,
        stderr: String,
    },

    #[error("OCI wait failed: {context}: {stderr}")]
    OciWaitFailed {
        context: &'static str,
        stderr: String,
    },

    #[error("OCI stop failed: {context}: {stderr}")]
    OciStopFailed {
        context: &'static str,
        stderr: String,
    },

    #[error("OCI remove failed: {context}: {stderr}")]
    OciRemoveFailed {
        context: &'static str,
        stderr: String,
    },

    #[error("OCI undeclared mount: {path}")]
    OciUndeclaredMount { path: String },

    /// Workspace/output mounts resolved to overlapping host paths: the two
    /// mounts must be distinct host paths.
    #[error("OCI mount conflict: {detail}")]
    OciMountConflict { detail: String },

    /// Unsupported namespace/identity config, refused by the pre-flight
    /// probe before any container/`create` argv exists. `mode` is `None`
    /// when the engine mode could not be determined.
    #[error("OCI identity unsupported for {engine:?} (mode {mode:?}): {reason}")]
    OciIdentityUnsupported {
        engine: crate::executor::sandbox_spec::SandboxEngine,
        mode: Option<crate::executor::sandbox_spec::EngineMode>,
        reason: String,
    },

    #[error("OCI secret leak suspected at {path}")]
    OciSecretLeakSuspected { path: String },

    /// Confirmed secret leak in output after completion (cf. `OciSecretLeakSuspected`).
    #[error("OCI secret leak detected in output for {run_id}")]
    OciSecretLeakDetected { run_id: String },

    /// Trusted-host execution without acknowledgement; fires at `Config::load`
    /// before any subprocess, so a failing daemon never starts the worker.
    #[error("trusted-host execution requires reduced_containment_acknowledged: true in config")]
    ReducedContainmentNotAcknowledged,

    #[error("OCI image is not digest-pinned: {reference}")]
    OciImageNotDigestPinned { reference: String },

    #[error("OCI image digest mismatch for {reference}: expected {expected}, found {found:?}")]
    OciImageDigestMismatch {
        reference: String,
        expected: String,
        found: Vec<String>,
    },

    #[error("OCI image architecture mismatch for {reference}: expected {expected}, found {found}")]
    OciImageArchitectureMismatch {
        reference: String,
        expected: String,
        found: String,
    },

    #[error("OCI image missing for {reference}: pull is disabled")]
    OciImageMissing { reference: String },

    #[error("OCI image inspect failed for {reference}: {detail}")]
    OciImageInspectFailed { reference: String, detail: String },

    /// Disk-pressure watchdog breached on `path`'s filesystem: free space
    /// below the `reserved_host_disk_mb` floor. Only constructed by
    /// `DiskPressureGuard::try_acquire_oci`.
    #[error("OCI dispatch refused: host disk pressure on {path} (device {device_id}): {free_bytes} bytes free < {reserved_bytes} bytes reserved")]
    OciDiskPressure {
        path: String,
        device_id: u64,
        free_bytes: u64,
        reserved_bytes: u64,
    },

    /// Readiness checks failed; always built from current observations.
    #[error("OCI readiness unavailable: {failed_checks:?}")]
    OciReadinessUnavailable {
        failed_checks: Vec<ReadinessFailure>,
    },

    /// `message` is already scrubbed of credential names and the resolved
    /// API-key value. Classification: 400/401/404 terminal operator faults;
    /// everything else infrastructure.
    #[error("LLM API status {status}: {message}")]
    LlmApi { status: u16, message: String },

    /// `reason` is bounded and secret-scrubbed by call sites (see
    /// `ChatResponse::refusal_error`). Deterministic per prompt/model, so
    /// Terminal — never a silent empty result or a retry loop.
    #[error("model refusal: {reason}")]
    ModelRefusal { reason: String },

    #[error("{0}")]
    Other(String),
}

pub type CaduceusResult<T> = Result<T, CaduceusError>;
