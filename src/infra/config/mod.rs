//! Configuration: typed loader for the YAML configuration file and the
//! env-variable overrides.
//!
//! The public [`Config`] is the daemon's canonical view. It is built
//! from a [`RawConfig`] deserialisation layer with
//! `#[serde(deny_unknown_fields)]` so unknown keys fail closed at parse
//! time. All
//! validation (regex compilation, allowlist syntax, repo slug
//! validation, durations, label uniqueness, GitHub-credential denial)
//! happens in [`Config::from_raw`] so callers see one consolidated
//! `CaduceusError::Config` instead of scattered parse errors.
//!
//! Tests must use [`Config::test_defaults`] rooted at a temp dir; the
//! daemon never relies on a host-dependent `Config::defaults()`
//! constructor.
//!
//! Public field list, semantics, and defaults are pinned here —
//! every field documented must be present.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::executor::SandboxEngine;
use crate::infra::error::{CaduceusError, CaduceusResult};
pub use crate::review::gate::GateMode;
use crate::review::{CheckConclusion, ConclusionMap};

/// GitHub App credentials for installation-token authentication.
/// When a `github_app` block is present, App auth takes
/// precedence over the static token chain (`resolve_auth_plan`);
/// the API client's `GitHubAppProvider` then exchanges app JWTs
/// for per-installation tokens. Key material
/// itself is never stored in YAML: `private_key_path` names a
/// `.pem` file on disk and `private_key_env` names the
/// environment variable holding the PEM.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GitHubAppConfig {
    /// GitHub App ID (numeric, from the app settings page). Required > 0.
    pub app_id: u64,
    /// Path to the app private key (`.pem` file). Mutually exclusive
    /// with `private_key_env`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub private_key_path: Option<PathBuf>,
    /// Name of the environment variable holding the PEM contents.
    /// Mutually exclusive with `private_key_path`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub private_key_env: Option<String>,
    /// Optional installation pin. When set, every repo resolves to
    /// this installation (single-installation deployment) and even
    /// repo-less calls use its token; when absent, the installation
    /// is resolved per owner via the API.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub installation_id: Option<u64>,
}

/// Raw `github_app` block as decoded from YAML. `app_id` is optional
/// here so a missing key surfaces as a validation error naming the
/// field instead of an opaque serde failure.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RawGitHubAppConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_id: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub private_key_path: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub private_key_env: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub installation_id: Option<u64>,
}

impl GitHubAppConfig {
    /// Validate + resolve a raw block. Errors are the `from_raw`
    /// push-style messages (field-named, no secret material).
    pub fn from_raw(raw: &RawGitHubAppConfig) -> Result<Self, Vec<String>> {
        let mut errors = Vec::new();
        let app_id = match raw.app_id {
            None => {
                errors.push("github_app.app_id is required".to_string());
                0
            }
            Some(0) => {
                errors.push("github_app.app_id must be > 0".to_string());
                0
            }
            Some(id) => id,
        };
        let private_key_path = raw
            .private_key_path
            .as_ref()
            .filter(|p| !p.as_os_str().is_empty())
            .cloned()
            .map(expand_leading_tilde);
        if let Some(ref path) = private_key_path {
            if !path.is_absolute() {
                errors.push(format!(
                    "github_app.private_key_path must be an absolute path: {}",
                    path.display()
                ));
            }
        }
        let private_key_env = raw
            .private_key_env
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        match (&private_key_path, &private_key_env) {
            (Some(_), Some(_)) => errors.push(
                "github_app: set exactly one of private_key_path / private_key_env, got both"
                    .to_string(),
            ),
            (None, None) => errors.push(
                "github_app: set exactly one of private_key_path / private_key_env".to_string(),
            ),
            (None, Some(name)) if !is_valid_env_var_name(name) => errors.push(format!(
                "github_app.private_key_env is not a valid environment variable name: {name:?}"
            )),
            _ => {}
        }
        if raw.installation_id == Some(0) {
            errors.push("github_app.installation_id must be > 0 when set".to_string());
        }
        if errors.is_empty() {
            Ok(Self {
                app_id,
                private_key_path,
                private_key_env,
                installation_id: raw.installation_id,
            })
        } else {
            Err(errors)
        }
    }

    /// Load the PEM private key from the configured source. The
    /// returned value is secret: callers register it with
    /// `register_secret_value` and never log it. Errors name only
    /// the source (path or env var name), never key material. A
    /// key file wider than 0600 is refused before reading;
    /// env-sourced keys are unaffected.
    pub fn load_private_key_pem(&self, env: &dyn token::TokenEnv) -> CaduceusResult<String> {
        if let Some(path) = &self.private_key_path {
            let pem = read_private_key_file(path)?;
            return non_empty_pem(pem).ok_or_else(|| {
                CaduceusError::TokenResolution(format!(
                    "github_app private key at {} is empty",
                    path.display()
                ))
            });
        }
        let name = self.private_key_env.as_deref().ok_or_else(|| {
            CaduceusError::TokenResolution(
                "github_app config carries no private key source".to_string(),
            )
        })?;
        let pem = env.get(name).ok_or_else(|| {
            CaduceusError::TokenResolution(format!(
                "github_app private key env var {name} is unset or empty"
            ))
        })?;
        non_empty_pem(pem).ok_or_else(|| {
            CaduceusError::TokenResolution(format!(
                "github_app private key env var {name} is empty"
            ))
        })
    }
}

/// Read the PEM at *path*, refusing a file wider than 0600
/// before any key material is read:
/// group/other permission bits are an operator
/// misconfiguration that fails at load rather than loading
/// silently. The mode is taken from the opened handle so the
/// check and the read cover the same file. Errors name only
/// the path (and, for a refusal, the mode) — never key
/// material.
fn read_private_key_file(path: &Path) -> CaduceusResult<String> {
    use std::io::Read;

    let mut file = std::fs::File::open(path).map_err(|err| {
        CaduceusError::TokenResolution(format!(
            "github_app private key read failed for {}: {err}",
            path.display()
        ))
    })?;
    #[cfg(unix)]
    {
        let metadata = file.metadata().map_err(|err| {
            CaduceusError::TokenResolution(format!(
                "github_app private key read failed for {}: {err}",
                path.display()
            ))
        })?;
        refuse_wide_key_file(&metadata, path)?;
    }
    let mut pem = String::new();
    file.read_to_string(&mut pem).map_err(|err| {
        CaduceusError::TokenResolution(format!(
            "github_app private key read failed for {}: {err}",
            path.display()
        ))
    })?;
    Ok(pem)
}

/// Refuse a key file carrying any group/other permission bits
/// — wider than 0600. 0600 and tighter
/// (e.g. 0400) load; anything readable by group or other is
/// refused by name and mode only.
#[cfg(unix)]
fn refuse_wide_key_file(metadata: &std::fs::Metadata, path: &Path) -> CaduceusResult<()> {
    use std::os::unix::fs::PermissionsExt;

    let mode = metadata.permissions().mode() & 0o777;
    if mode & 0o077 != 0 {
        return Err(CaduceusError::TokenResolution(format!(
            "github_app private key file {} has mode {mode:04o}; \
             wider than 0600 refused — chmod 600 {}",
            path.display(),
            path.display()
        )));
    }
    Ok(())
}

fn non_empty_pem(pem: String) -> Option<String> {
    let trimmed = pem.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn is_valid_env_var_name(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(first) if first.is_ascii_alphabetic() || first == '_' => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Default values the daemon falls back to when an operator omits a
/// field.
pub const DEFAULT_POLL_INTERVAL_SECONDS: u64 = 120;
pub const DEFAULT_RUN_TIMEOUT_SECONDS: u64 = 3600;
pub const DEFAULT_HTTP_TIMEOUT_SECONDS: u64 = 60;
pub const DEFAULT_GIT_TIMEOUT_SECONDS: u64 = 300;
pub const DEFAULT_TRANSCRIPT_MAX_BYTES: u64 = 10 * 1024 * 1024;
/// Live `processor.log` size that triggers rotation. `0` disables
/// rotation (unbounded append). Default 10 MiB.
pub const DEFAULT_LOG_MAX_BYTES: u64 = 10 * 1024 * 1024;
/// Rotated archives (`processor.log.1` … `.N`) to retain. The live
/// file is extra. `0` disables rotation. Default 5 (~60 MiB bound
/// with the default size).
pub const DEFAULT_LOG_KEEP_FILES: u32 = 5;
/// Highest `log_keep_files` accepted. Each rotation renames one file
/// per kept archive; a larger value would stall the log writer.
pub const MAX_LOG_KEEP_FILES: u32 = 1024;
/// Lowest positive `log_max_bytes` accepted. A smaller positive
/// value would make nearly every record pay a rotation attempt
/// (stat + archive shift + reopen) on the writer thread; `0`
/// disables rotation and stays accepted.
pub const MIN_LOG_MAX_BYTES: u64 = 4096;
pub const DEFAULT_RUN_RETENTION_DAYS: u64 = 30;
/// Default age bound for review-history rows. The newest row per
/// `(repo, pr, head_sha)` is always retained (the publication
/// finalize path requires it); older rows past this window are
/// pruned in batches on the tick.
pub const DEFAULT_REVIEW_HISTORY_RETENTION_DAYS: u64 = 90;
pub const DEFAULT_STALE_RUN_HOURS: u64 = 1;
pub const DEFAULT_WORKTREE_GC_OLDER_THAN_DAYS: u64 = 1;
pub const DEFAULT_WORKTREE_GC_DISABLED: bool = false;
/// Default byte ceiling for worker transcripts/results/previews/
/// heartbeats under `<state_dir>/runs/`. Retention deletes
/// oldest-first past this bound; `0` disables the ceiling (age
/// window only). The 1-hour freshness floor always wins.
pub const DEFAULT_RUN_ARTIFACT_BYTES_CEILING: u64 = 512 * 1024 * 1024;
/// Default byte ceiling for review capture records under
/// `<state_dir>/capture/`. `0` disables.
pub const DEFAULT_CAPTURE_BYTES_CEILING: u64 = 512 * 1024 * 1024;
/// Default byte ceiling for terminal OCI run directories under
/// `<state_dir>/oci-runs/`. `0` disables.
pub const DEFAULT_OCI_RUN_BYTES_CEILING: u64 = 2 * 1024 * 1024 * 1024;
/// Default byte ceiling for `<state_dir>/attic/` archives.
/// Reserved: parsed and validated only — no sweep enforces it.
/// `0` disables.
pub const DEFAULT_ATTIC_BYTES_CEILING: u64 = 2 * 1024 * 1024 * 1024;
pub const DEFAULT_MAX_ATTEMPTS_PER_REVIEW: u32 = 3;
pub const DEFAULT_RETRY_BACKOFF_SECONDS: u64 = 300;

pub const DEFAULT_API_BASE: &str = "https://api.github.com";
pub const DEFAULT_WORKER_PARALLELISM: u32 = 1;
pub const MAX_WORKER_PARALLELISM: u32 = 64;
/// Default per-repository concurrency cap. `1` preserves the
/// one-worker-per-repo bound; raise it (together with
/// `worker_parallelism`) to overlap distinct same-repo targets.
/// Effective same-repo concurrency within one tick process is
/// `min(global permits available, per_repo_parallelism)`; the cap
/// is per-process, so overlapping tick processes multiply it
/// host-wide (per-target leases still prevent the identical
/// revision running twice).
pub const DEFAULT_PER_REPO_PARALLELISM: u32 = 1;
pub const MAX_PER_REPO_PARALLELISM: u32 = 64;
/// Multiplier applied to `worker_parallelism` to derive the default
/// `max_reviews_per_tick` admission budget.
pub const DEFAULT_MAX_REVIEWS_PER_TICK_MULTIPLIER: u32 = 4;
pub const DEFAULT_SCHEDULER_LEASE_TTL_SECONDS: u64 = 60;
pub const DEFAULT_WORKER_LEASE_TTL_SECONDS: u64 = 600;
pub const DEFAULT_SCHEDULER_TRANSACTION_BUDGET_MS: u64 = 100;
pub const DEFAULT_DRAIN_TIMEOUT_SECONDS: u64 = 30;
pub const DEFAULT_BACKPRESSURE_BUDGET_MS: u64 = 5000;
pub const DEFAULT_CIRCUIT_FAILURE_THRESHOLD: u32 = 3;
pub const DEFAULT_CIRCUIT_BACKOFF_SECONDS: &[u64] = &[30, 120, 600];
pub const DEFAULT_CIRCUIT_OPEN_INTERVAL_SECONDS: u64 = 1800;
pub const DEFAULT_CIRCUIT_MAX_DEGRADED_SECONDS: u64 = 86400;
pub const DEFAULT_DISCOVERY_MAX_PAGES: u32 = 20;
pub const MAX_DISCOVERY_MAX_PAGES: u32 = 1_000;
pub const MAX_EXPERT_ROUNDS: u64 = 500;
pub const MAX_EXPERT_CALLS: u64 = 2_000;
pub const MAX_EXPERT_TOKENS: u64 = 100_000_000;
pub const MAX_EXPERT_TOOL_BYTES: u64 = 64 * 1024 * 1024;
/// Default trusted-comment re-review trigger.
pub const DEFAULT_RERUN_COMMAND: &str = "/caduceus review";
/// Default: cancel a review whose PR merged (pre-dispatch, in-flight,
/// finalize). `false` restores publish-on-merge.
pub const DEFAULT_CANCEL_IF_MERGED: bool = true;
/// Default cadence for the in-flight merge watcher (seconds).
pub const DEFAULT_MERGE_POLL_INTERVAL_SECONDS: u64 = 30;
/// Default per-review token ceiling across all stages
/// (recommended preset): above the B3 worst-case pool so
/// normal reviews never bind and the pool is never inverted
/// against the derived lane walls. Only non-converging
/// reviews reach it, where later stages are skipped at their
/// launch checks and the review publishes partial coverage.
pub const DEFAULT_TOKEN_CEILING: u64 = 20_000_000;

/// Default per-review token ceiling under the `frugal` budget
/// preset: half the recommended ceiling, still above typical
/// (converging) pooled spend so ordinary reviews never bind.
pub const DEFAULT_TOKEN_CEILING_FRUGAL: u64 = 10_000_000;

/// Serde default for [`ReviewConfig::token_ceiling`]: payloads
/// written before the field existed deserialize with the
/// recommended-preset ceiling instead of failing load.
fn default_token_ceiling() -> u64 {
    DEFAULT_TOKEN_CEILING
}

/// Default prep non-deleted file inclusion cap (`review.max_changed_files`).
pub const DEFAULT_MAX_CHANGED_FILES: usize = crate::review::engine::prep::MAX_CHANGED_FILES;

fn default_max_changed_files() -> usize {
    DEFAULT_MAX_CHANGED_FILES
}

fn default_tool_batching() -> bool {
    true
}

pub const DEFAULT_REPO_STORAGE_ROOT: &str = "repos";
pub const DEFAULT_STATE_BACKEND: &str = "json";

/// OCI image pull policy.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OciPullPolicy {
    Never,
    #[default]
    IfMissing,
    Always,
}

pub const DEFAULT_SANDBOX_STOP_TIMEOUT_SECONDS: u64 = 10;
pub const DEFAULT_SANDBOX_KILL_TIMEOUT_SECONDS: u64 = 5;
pub const DEFAULT_SANDBOX_RECONCILE_TIMEOUT_SECONDS: u64 = 60;
pub const DEFAULT_SANDBOX_RESERVED_HOST_DISK_MB: u64 = 2048;

/// Resolved sandbox section. `image` is required — no default.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SandboxConfig {
    pub engine: SandboxEngine,
    /// Full immutable image reference `name@sha256:<64 hex>`.
    pub image: String,
    pub pull_policy: OciPullPolicy,
    pub resources: SandboxResources,
    pub network: SandboxNetwork,
    pub pass_env: Vec<String>,
    /// Declarative worker model (`sandbox.model`): emitted to the
    /// worker as `CADUCEUS_SANDBOX_MODEL` only when declared.
    /// Undeclared ⇒ the key is absent from the worker env; never
    /// serialised as null.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Declarative worker gateway base URL (`sandbox.base_url`):
    /// emitted as `CADUCEUS_SANDBOX_BASE_URL` only when declared.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    /// Declarative verifier model (`sandbox.verifier_model`):
    /// requires `model` at load; resolution falls back to
    /// `model` (mirrors the host verifier→model fallback).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verifier_model: Option<String>,
    pub stop_timeout_seconds: u64,
    pub kill_timeout_seconds: u64,
    pub reconcile_timeout_seconds: u64,
    pub reserved_host_disk_mb: u64,
}

impl SandboxConfig {
    /// Resolved verifier model for the worker: the declared
    /// `verifier_model`, else `model`, else `None`.
    /// Resolution-side only — an undeclared verifier emits no
    /// `CADUCEUS_SANDBOX_VERIFIER_MODEL` key.
    #[doc(hidden)]
    pub fn resolved_verifier_model(&self) -> Option<&str> {
        self.verifier_model.as_deref().or(self.model.as_deref())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SandboxResources {
    pub cpus: f64,
    pub memory_mb: u64,
    pub pids: u64,
    pub tmpfs_mb: u64,
    pub shm_mb: u64,
}

/// Closed two-variant network mode for the OCI sandbox
/// (`sandbox.network`).
///
/// `None` (the default) renders `--network none` — loopback-only, no
/// network access. `Unrestricted` renders the engine's default
/// isolated bridge (`--network bridge` on both Docker and Podman):
/// NAT'd outbound egress with **no** host namespace joining — it is
/// **not** host networking. Host networking is structurally
/// unrepresentable: no variant maps to `--network host`, and any
/// other YAML token (`host`, `bridge`, unknown names) fails at serde
/// parse time as an unknown variant.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SandboxNetwork {
    /// `--network none` — loopback-only, no network access (the
    /// default).
    #[default]
    None,
    /// The engine's default isolated bridge (`--network bridge`) —
    /// NAT'd outbound egress, never host networking.
    Unrestricted,
}

/// Raw layer — mirrors the schema with all-`Option` fields.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RawSandboxConfig {
    pub engine: Option<SandboxEngine>,
    pub image: Option<String>,
    pub pull_policy: Option<OciPullPolicy>,
    pub resources: Option<RawSandboxResources>,
    pub network: Option<SandboxNetwork>,
    #[serde(default, deserialize_with = "de_reject_null")]
    pub pass_env: Option<Vec<String>>,
    pub model: Option<String>,
    pub base_url: Option<String>,
    pub verifier_model: Option<String>,
    pub stop_timeout_seconds: Option<u64>,
    pub kill_timeout_seconds: Option<u64>,
    pub reconcile_timeout_seconds: Option<u64>,
    pub reserved_host_disk_mb: Option<u64>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RawSandboxResources {
    pub cpus: Option<f64>,
    pub memory_mb: Option<u64>,
    pub pids: Option<u64>,
    pub tmpfs_mb: Option<u64>,
    pub shm_mb: Option<u64>,
}

/// Resolved `review:` section. `None` on `Config` means the block
/// is absent — review is disabled and no downstream code may
/// read it (presence of the block enables review; the
/// `autoreview` GitHub label is reserved and INERT — no daemon code
/// polls it, and PR eligibility never requires it).
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReviewConfig {
    /// Operator instruction injected into the review prompt.
    /// Empty string means no section is rendered.
    #[serde(default)]
    pub instruction: String,
    /// Review draft PRs. Default `false` (drafts are skipped with
    /// `review_skipped_draft` per).
    pub draft_pull_requests: bool,
    /// Trigger command for trusted-comment re-review.
    /// A PR comment line equal to this (case-insensitive,
    /// whitespace-normalized) from a `feedback_author_allowlist`
    /// author enqueues an explicit re-review of the current head SHA.
    /// Default `/caduceus review`. Validated non-empty and must start
    /// with `/`.
    pub rerun_command: String,
    /// Per-repo fork trust policy. `None` =
    /// block absent = default OFF: every fork PR is skipped with
    /// `review_skipped_fork_unsupported` (default behaviour).
    /// `Some` = the operator declared a `fork_policy:`
    /// block; the resolved `allow_fork_prs` list names the watched
    /// repos opted INTO fork PR review via the quarantine fetch path.
    pub fork_policy: Option<ForkPolicy>,
    /// How each review generation reaches the PR.
    /// `Update` (default) PATCHes the single sticky comment in place;
    /// `NewComment` publishes a fresh comment per generation, leaving
    /// history untouched; `UpdateNotifyOnChange` PATCHes the sticky
    /// like `Update` and additionally publishes one fresh notify
    /// comment on first publication and whenever the verdict differs
    /// from the previous generation's. Absent key = `Update`;
    /// unknown value = hard config error (the lesson).
    pub publication_mode: PublicationMode,
    /// Engine selector: `in_process` (default) or `oci`
    /// (permanently selectable rollback).
    pub engine: ReviewEngine,
    /// Verifier gate regime (`review.gate_mode`).
    /// `SeverityVerdict` (default) persists a confirmed blocking
    /// finding at its severity when the evidence resolved and the
    /// category agrees — confidence is display-only there.
    /// `ConfidenceBands` is the rollback to the banded gate that
    /// caps confirmed rows below 70%. Absent key = `SeverityVerdict`;
    /// unknown value = hard config error.
    #[serde(default)]
    pub gate_mode: GateMode,
    /// Display-only confidence collapse: persisted
    /// findings with confidence BELOW this threshold (percent,
    /// 0..=100) render inside one collapsed section at the
    /// end of the sticky (count + threshold in the heading;
    /// each finding still expandable with its exact
    /// confidence). Default `40` — the low band-aligned
    /// preset (Medium and above): gate-decided findings
    /// are all ≥40 so it collapses nothing there; rare
    /// gate-exempt rows below 40 (Legacy/StaticExempt/
    /// GateOff/VerifierError strata persist finder confidence
    /// verbatim) also collapse, count and expand retained.
    /// Raise to `70` for High only. Display only — no effect on
    /// gating, verdict, ranking, or persistence.
    #[serde(default)]
    pub min_display_confidence: Option<u8>,
    /// Hold back auto-review admission for heads whose CI is
    /// already known-red. Default `true`: a head with failed CI
    /// is recorded as a CI rejection and skipped; later polls
    /// re-check it and admit the same head once its CI is no
    /// longer red (no new commit needed). Pending or absent CI
    /// admits immediately. `false` admits every head,
    /// including known-red ones.
    pub require_ci_pass: bool,
    /// Cancel a review when its PR merges (pre-dispatch skip,
    /// in-flight kill, finalize quiet skip). Default `true`.
    /// `false` restores the previous publish-on-merge behaviour.
    pub cancel_if_merged: bool,
    /// Publish the Spend & tokens footer on review comments.
    /// Default `false`: token/USD figures stay in logs and
    /// capture, off public comment text. The engine/tool-call
    /// provenance line renders either way.
    #[serde(default)]
    pub show_spend: bool,
    /// Execution-only tool batching: when true, multi-tool finder
    /// replies route through the batched dispatch path (prompts,
    /// schemas, and budgets unchanged) and serve in call order.
    /// Default `true`; rollback is flipping this off — the serial
    /// path is byte-identical and no state migrates.
    #[serde(default = "default_tool_batching")]
    pub tool_batching: bool,
    /// Token-keyed coverage inventory nudges at 35%/65% of
    /// the lane token ceiling, under-half coverage only.
    /// Default `true`; rollback is flipping this off.
    #[serde(default)]
    pub coverage_token_nudge: bool,
    /// Saturation-aware clean-exit guard: refuse a
    /// first model-volunteered exit at under-half coverage
    /// while evidence is still growing. Default `false`;
    /// rollback is flipping this off.
    #[serde(default)]
    pub saturation_clean_exit_guard: bool,
    /// Publish the advisory GitHub Check Run alongside the sticky
    /// comment. Default `true`: absent key and absent block
    /// both resolve on.
    #[serde(default)]
    pub checks_enabled: bool,
    /// Per-outcome Check Run conclusion overrides.
    #[serde(default)]
    pub check_conclusions: CheckConclusionsConfig,
    /// How often the in-flight merge watcher polls GitHub while a
    /// worker runs. Default `30`. Must be `> 0`.
    pub merge_poll_interval_seconds: u64,
    /// Per-review token ceiling across all stages:
    /// counted per response (prompt+completion), checked only
    /// at stage launch points; crossing it skips later stages
    /// at their launch checks and the review reports partial
    /// coverage — never aborts a running call. Default
    /// `20_000_000` — we recommend leaving this at the default
    /// for the best experience. Must be `> 0`.
    #[serde(default = "default_token_ceiling")]
    pub token_ceiling: u64,
    /// Non-deleted file inclusion cap per prep bundle. Default
    /// `300`; must be `> 0` and `<= MAX_RAW_CHANGED_FILES`.
    #[serde(default = "default_max_changed_files")]
    pub max_changed_files: usize,
    /// Per-review budget posture: how the derived bucket walls
    /// and the default token ceiling are scaled. `recommended`
    /// (default) is behaviour-identical to the pre-preset config;
    /// `frugal` geometry-preserving scales the walls and halves
    /// the ceiling default; `expert` keeps recommended walls and
    /// honours `limits` overrides. Unknown value = hard config
    /// error. An explicit `token_ceiling` always wins over the
    /// preset default.
    #[serde(default)]
    pub budget_preset: BudgetPreset,
    /// Expert per-field budget overrides (only honoured — and
    /// only accepted at load — under `budget_preset: expert`).
    #[serde(default)]
    pub limits: ExpertLimits,
    /// Per-review USD ceiling in integer micro-USD, judged at
    /// standard undiscounted rates; `None` = unset
    /// (governor off, no USD line anywhere). Derived at load
    /// from the YAML dollar value; never accumulated in floats.
    #[serde(default)]
    pub usd_ceiling_micro: Option<u64>,
    /// Automatic USD rates sourcing (gateway fetch, registry
    /// fetch, fetched-cache reuse) runs only when this resolves
    /// on. Absent key follows the ceiling; explicit `false`
    /// leaves hand-written `usd_rates` overrides as the only
    /// pricing source. Resolved to a plain bool at load.
    #[serde(default)]
    pub usd_pricing_lookup: bool,
    /// Standard (undiscounted manufacturer-list) rates per
    /// configured model id, integer nano-USD per million
    /// tokens per leg category. Empty when unset. While a
    /// ceiling is set every configured stage model must have
    /// an entry (load error otherwise).
    #[serde(default)]
    pub usd_rates: std::collections::BTreeMap<String, UsdRates>,
    /// Provenance of each entry in `usd_rates`: config override,
    /// fresh gateway fetch, models.dev registry card, or stale
    /// gateway cache (stale still binds). Recorded at load so
    /// doctor can render the pricing-source row; absent key =
    /// unresolved. Models
    /// resolved only through the worker wire transpose
    /// (`apply_usd_posture` callers) carry no entry here —
    /// doctor reports the host load-time resolution.
    #[serde(default)]
    pub usd_rate_sources: std::collections::BTreeMap<String, UsdRateSource>,
    /// Optional model context window override (`0` disables prompt guard;
    /// non-zero values must exceed `MIN_RESERVED_CONTEXT_WINDOW_TOKENS`).
    #[serde(default)]
    pub context_window_tokens: Option<u64>,
    #[serde(default)]
    pub discovered_context_windows: std::collections::BTreeMap<String, u64>,
    #[serde(default)]
    pub discovered_context_window_sources: std::collections::BTreeMap<String, ContextWindowSource>,
}

/// Provenance of a model's resolved context window.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum ContextWindowSource {
    Override,
    Gateway { fetched_at_unix: i64 },
    Registry { fetched_at_unix: i64 },
    StaleGateway { fetched_at_unix: i64 },
    Default,
}

/// Where a model's USD rate card resolved from at config load,
/// in precedence order: hand-written `usd_rates` override,
/// fresh gateway fetch (cache age ≤ 24h), models.dev
/// registry card (registry fetch age ≤ 7d), stale gateway
/// cache.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum UsdRateSource {
    Override,
    Fetched { fetched_at_unix: i64 },
    Registry { fetched_at_unix: i64 },
    Stale { fetched_at_unix: i64 },
}

/// Standard-rate card for one configured model id (fairness
/// basis): manufacturer-list undiscounted prices as
/// integer nano-USD per million tokens, per canonical leg
/// category. `cache_write` defaults to `input` and `reasoning`
/// to `output` at pricing time when unset.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UsdRates {
    pub input_nano: u64,
    pub cache_read_nano: u64,
    #[serde(default)]
    pub cache_write_nano: Option<u64>,
    pub output_nano: u64,
    #[serde(default)]
    pub reasoning_nano: Option<u64>,
    #[serde(default)]
    pub long_context: Option<UsdLongContextRates>,
    /// Fetched prompt-size tiers (gateway `pricing.overrides`
    /// `min_prompt_tokens` entries): the tier with the
    /// highest threshold strictly below a response's total
    /// prompt tokens prices that response, unset legs
    /// inheriting the base card. Empty for hand-written cards
    /// (which use the single inclusive `long_context` tier
    /// instead) and for tierless fetched cards; serialized
    /// only when non-empty so tierless cards stay
    /// byte-identical on the worker wire and in the pricing
    /// cache, and pre-tier cache files decode as empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub context_tiers: Vec<UsdContextTier>,
}

/// Long-context tier of a standard-rate card: applies to every
/// leg of a response whose billable input reaches
/// `threshold_tokens`; each unset leg falls back to the base
/// card's rate for that leg.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UsdLongContextRates {
    pub threshold_tokens: u64,
    #[serde(default)]
    pub input_nano: Option<u64>,
    #[serde(default)]
    pub cache_read_nano: Option<u64>,
    #[serde(default)]
    pub cache_write_nano: Option<u64>,
    #[serde(default)]
    pub output_nano: Option<u64>,
    #[serde(default)]
    pub reasoning_nano: Option<u64>,
}

/// One fetched prompt-size tier of a standard-rate card:
/// applies when a response's total prompt tokens are
/// STRICTLY greater than `threshold_tokens` (the publisher's
/// `min_prompt_tokens` semantics — note the inclusive
/// threshold of the hand-written `UsdLongContextRates`
/// above); each unset leg falls back to the base card's rate
/// for that leg. A card carries these only when fetched, and
/// `long_context` only when hand-written — never both.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UsdContextTier {
    pub threshold_tokens: u64,
    #[serde(default)]
    pub input_nano: Option<u64>,
    #[serde(default)]
    pub cache_read_nano: Option<u64>,
    #[serde(default)]
    pub cache_write_nano: Option<u64>,
    #[serde(default)]
    pub output_nano: Option<u64>,
    #[serde(default)]
    pub reasoning_nano: Option<u64>,
}

/// Which review engine executes admitted reviews
/// (`review.engine`): `in_process` (default) runs the static
/// engine inside the daemon tick; `oci` keeps the shipped
/// sandbox worker path byte-for-byte and stays permanently
/// selectable as the rollback. Absent key = `InProcess`;
/// unknown value = hard config error.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewEngine {
    Oci,
    #[default]
    InProcess,
}

/// How each review generation reaches the PR: PATCH the single sticky
/// comment in place (`update`, default), publish a fresh comment per
/// generation (`new_comment` — history stays as-is; the banner is
/// suppressed because the fresh comment is the visibility), or PATCH
/// the sticky plus publish one fresh notify comment when the verdict
/// changes (`update_notify_on_change` — the banner renders, because
/// the sticky lane is the `update` machinery).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PublicationMode {
    #[default]
    Update,
    NewComment,
    UpdateNotifyOnChange,
}

/// Per-review budget posture (`review.budget_preset`):
/// scales the diff-derived bucket walls and picks the default
/// token ceiling. `Recommended` (default) leaves every derived
/// value untouched; `Frugal` applies the geometry-preserving
/// scale (rounds
/// floored at the measured pooled t90, tokens/calls scaled by
/// the same effective ratio, ceiling default halved); `Expert`
/// keeps recommended walls and honours [`ExpertLimits`]
/// field-by-field. Absent key = `Recommended`; unknown value =
/// hard config error (resolution-site match, the house lesson).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BudgetPreset {
    #[default]
    Recommended,
    Frugal,
    Expert,
}

impl BudgetPreset {
    /// Lowercase config/wire name (`recommended` / `frugal` /
    /// `expert`), exhaustive so a future variant cannot ride
    /// an unrecorded echo (capture `budget_preset`).
    pub fn as_str(self) -> &'static str {
        match self {
            BudgetPreset::Recommended => "recommended",
            BudgetPreset::Frugal => "frugal",
            BudgetPreset::Expert => "expert",
        }
    }

    /// Default per-review token ceiling when `token_ceiling` is
    /// unset in config.
    pub fn default_token_ceiling(self) -> u64 {
        match self {
            BudgetPreset::Frugal => DEFAULT_TOKEN_CEILING_FRUGAL,
            BudgetPreset::Recommended | BudgetPreset::Expert => DEFAULT_TOKEN_CEILING,
        }
    }
}

/// Expert per-field budget overrides (`review.limits`).
/// Each `Some` replaces the corresponding bucket-derived (or
/// preset-scaled) loop-budget field; `None` keeps the derived
/// value. Only accepted under `budget_preset: expert`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExpertLimits {
    pub rounds: Option<usize>,
    pub calls: Option<usize>,
    pub tokens: Option<u64>,
    pub tool_bytes: Option<usize>,
}

/// Per-repo fork trust policy. Default OFF:
/// an absent or empty `allow_fork_prs` list means "no fork PRs
/// allowed anywhere" — default behaviour is preserved byte-for-byte
/// for every repo not listed.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ForkPolicy {
    /// Repos (`owner/repo` slugs) opted into fork PR review via the
    /// quarantine fetch path. Every slug must also appear in the
    /// top-level `watched_repos` (validated in `from_raw`).
    pub allow_fork_prs: Vec<String>,
}

impl ForkPolicy {
    /// Whether the fork `owner/repo` full name is trusted. Slugs are
    /// matched exactly (GitHub slugs are lower-case; watched-repo
    /// validation in `from_raw` rejects case variants). An empty
    /// allow-list denies everything — default OFF.
    pub fn is_allowed(&self, full_name: &str) -> bool {
        self.allow_fork_prs.iter().any(|slug| slug == full_name)
    }
}

/// Resolved `review.check_conclusions` overrides (defaults mirror
/// [`ConclusionMap::default`]).
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CheckConclusionsConfig {
    pub pass_suggestions: CheckConclusion,
    pub pass_warnings: CheckConclusion,
    pub partial: CheckConclusion,
    pub degraded: CheckConclusion,
    pub execution_error: CheckConclusion,
    pub superseded_running: CheckConclusion,
}

impl Default for CheckConclusionsConfig {
    fn default() -> Self {
        let map = ConclusionMap::default();
        Self {
            pass_suggestions: map.pass_suggestions,
            pass_warnings: map.pass_warnings,
            partial: map.partial,
            degraded: map.degraded,
            execution_error: map.execution_error,
            superseded_running: map.superseded_running,
        }
    }
}

impl CheckConclusionsConfig {
    pub fn to_conclusion_map(self) -> ConclusionMap {
        ConclusionMap {
            pass_suggestions: self.pass_suggestions,
            pass_warnings: self.pass_warnings,
            partial: self.partial,
            degraded: self.degraded,
            execution_error: self.execution_error,
            superseded_running: self.superseded_running,
        }
    }
}

/// Raw layer — optional per-outcome Check Run conclusion overrides.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RawCheckConclusionsConfig {
    #[serde(default, deserialize_with = "de_reject_null")]
    pub pass_suggestions: Option<String>,
    #[serde(default, deserialize_with = "de_reject_null")]
    pub pass_warnings: Option<String>,
    #[serde(default, deserialize_with = "de_reject_null")]
    pub partial: Option<String>,
    #[serde(default, deserialize_with = "de_reject_null")]
    pub degraded: Option<String>,
    #[serde(default, deserialize_with = "de_reject_null")]
    pub execution_error: Option<String>,
    #[serde(default, deserialize_with = "de_reject_null")]
    pub superseded_running: Option<String>,
}

/// Raw layer — mirrors the schema with all-`Option` fields.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RawReviewConfig {
    pub instruction: Option<String>,
    pub draft_pull_requests: Option<bool>,
    #[serde(default, deserialize_with = "de_reject_null")]
    pub rerun_command: Option<String>,
    #[serde(default, deserialize_with = "de_reject_null")]
    pub fork_policy: Option<RawForkPolicy>,
    #[serde(default, deserialize_with = "de_reject_null")]
    pub publication_mode: Option<String>,
    #[serde(default, deserialize_with = "de_reject_null")]
    pub engine: Option<String>,
    #[serde(default, deserialize_with = "de_reject_null")]
    pub gate_mode: Option<String>,
    pub min_display_confidence: Option<u64>,
    #[serde(default, deserialize_with = "de_reject_null")]
    pub require_ci_pass: Option<bool>,
    #[serde(default, deserialize_with = "de_reject_null")]
    pub cancel_if_merged: Option<bool>,
    pub show_spend: Option<bool>,
    pub tool_batching: Option<bool>,
    pub coverage_token_nudge: Option<bool>,
    pub saturation_clean_exit_guard: Option<bool>,
    pub checks_enabled: Option<bool>,
    #[serde(default, deserialize_with = "de_reject_null")]
    pub check_conclusions: Option<RawCheckConclusionsConfig>,
    pub merge_poll_interval_seconds: Option<u64>,
    #[serde(default, deserialize_with = "de_reject_null")]
    pub token_ceiling: Option<u64>,
    #[serde(default, deserialize_with = "de_reject_null")]
    pub max_changed_files: Option<u64>,
    #[serde(default, deserialize_with = "de_reject_null")]
    pub budget_preset: Option<String>,
    #[serde(default, deserialize_with = "de_reject_null")]
    pub limits: Option<RawExpertLimits>,
    #[serde(default, deserialize_with = "de_reject_null")]
    pub usd_ceiling: Option<f64>,
    #[serde(default, deserialize_with = "de_reject_null")]
    pub usd_pricing_lookup: Option<bool>,
    #[serde(default, deserialize_with = "de_reject_null")]
    pub usd_rates: Option<std::collections::BTreeMap<String, RawUsdRates>>,
    #[serde(default, deserialize_with = "de_reject_null")]
    pub context_window_tokens: Option<u64>,
}

/// Raw layer — one model's standard-rate card as written:
/// decimal $/Mtok strings, parsed exactly to integer
/// nano-USD/Mtok at resolution (never via floats).
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RawUsdRates {
    pub input: Option<String>,
    pub cache_read: Option<String>,
    pub cache_write: Option<String>,
    pub output: Option<String>,
    pub reasoning: Option<String>,
    pub long_context: Option<RawUsdLongContextRates>,
}

/// Raw layer — long-context tier as written (see
/// [`UsdLongContextRates`]).
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RawUsdLongContextRates {
    pub threshold_tokens: Option<u64>,
    pub input: Option<String>,
    pub cache_read: Option<String>,
    pub cache_write: Option<String>,
    pub output: Option<String>,
    pub reasoning: Option<String>,
}

/// Raw layer — expert limit overrides as written (all `u64`;
/// range-checked at resolution).
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RawExpertLimits {
    pub rounds: Option<u64>,
    pub calls: Option<u64>,
    pub tokens: Option<u64>,
    pub tool_bytes: Option<u64>,
}

/// Raw layer — mirrors the schema with all-`Option` fields.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RawForkPolicy {
    #[serde(default, deserialize_with = "de_reject_null")]
    pub allow_fork_prs: Option<Vec<String>>,
}

/// Caduceus configuration. Field semantics are pinned here.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub poll_interval_seconds: u64,
    pub state_dir: PathBuf,
    pub state_backend: String,
    pub log_path: PathBuf,
    /// Rotate the live log after this many bytes. `0` disables
    /// rotation (current-file unbounded). Positive values below
    /// [`MIN_LOG_MAX_BYTES`] are rejected. Default
    /// [`DEFAULT_LOG_MAX_BYTES`].
    pub log_max_bytes: u64,
    /// Number of rotated archives to keep beside the live log.
    /// `0` disables rotation. Values above [`MAX_LOG_KEEP_FILES`]
    /// are rejected. Default [`DEFAULT_LOG_KEEP_FILES`].
    pub log_keep_files: u32,
    pub workdir_base: PathBuf,
    pub watched_repos: Vec<String>,
    pub run_timeout_seconds: u64,
    pub http_timeout_seconds: u64,
    pub git_timeout_seconds: u64,
    /// Reserved: parsed and validated (> 0) but not consumed by any
    /// daemon code path.
    pub transcript_max_bytes: u64,
    pub run_retention_days: u64,
    /// Age bound (days) for review-history rows; the newest row
    /// per `(repo, pr, head_sha)` is never pruned. Must be > 0.
    pub review_history_retention_days: u64,
    /// Byte ceiling for `<state_dir>/runs/` artifacts beside the
    /// `run_retention_days` age window: oldest-first deletion
    /// until at or under the bound. `0` disables (age only).
    pub run_artifact_bytes_ceiling: u64,
    /// Byte ceiling for `<state_dir>/capture/` records. `0`
    /// disables.
    pub capture_bytes_ceiling: u64,
    /// Byte ceiling for `<state_dir>/oci-runs/` directories. `0`
    /// disables.
    pub oci_run_bytes_ceiling: u64,
    /// Byte ceiling for `<state_dir>/attic/` archives. Reserved:
    /// parsed and validated only — no sweep enforces it. `0`
    /// disables.
    pub attic_bytes_ceiling: u64,
    pub stale_run_hours: u64,
    /// Days of inactivity before a worktree is eligible for
    /// automatic GC. Default 1; set to a higher value to keep
    /// stale worktrees around longer.
    pub worktree_gc_older_than_days: u64,
    /// Disables the daemon's automatic worktree GC step entirely.
    /// Default `false`.
    pub worktree_gc_disabled: bool,
    pub max_attempts_per_review: u32,
    pub retry_backoff_seconds: u64,
    pub feedback_author_allowlist: Vec<String>,
    pub comment_forbidden_strings: Vec<String>,
    pub github_token: Option<String>,
    /// True when `github_token` was filled by the `gh auth
    /// token` rung during load (the load-time warning can
    /// precede logging setup, so the CLI re-emits it after
    /// init from this flag).
    /// Recomputed every load; never persisted.
    #[serde(skip)]
    pub github_token_from_gh_rung: bool,
    /// GitHub App installation-token auth, when a `github_app`
    /// block is configured. Takes precedence over the static token
    /// chain (see `resolve_auth_plan`).
    pub github_app: Option<GitHubAppConfig>,
    pub api_base: String,
    pub dry_run: bool,
    /// Maximum number of concurrent worker processes across all
    /// watched repos (the global pool semaphore, per tick
    /// process). Default 1. This knob alone does not
    /// parallelize one repository: same-repo overlap additionally
    /// requires `per_repo_parallelism` above 1.
    pub worker_parallelism: u32,
    /// Maximum number of workers that may run concurrently for a
    /// single repository **within one tick process**, across
    /// distinct targets (distinct PR revisions or distinct
    /// issues). Default 1 ([`DEFAULT_PER_REPO_PARALLELISM`])
    /// preserves the one-worker-per-repo bound (contended
    /// admissions defer via the requeue path rather than waiting
    /// in-tick). Raise it independently of `worker_parallelism`;
    /// the effective same-repo concurrency per process is
    /// `min(global permits available, per_repo_parallelism)`.
    /// The cap is per-process: overlapping tick processes sharing
    /// one state dir each apply their own cap, so host-wide
    /// same-repo concurrency can reach the cap × the number of
    /// overlapping processes. The same PR revision (or issue) is
    /// still never executed twice concurrently at any setting —
    /// that exclusion is per-target and host-wide, enforced by
    /// the worker lease and the pool's per-target lock.
    /// Must be `> 0`.
    pub per_repo_parallelism: u32,
    /// Per-tick admission budget for Auto Review targets — the
    /// maximum number of new PR head revisions a single tick admits.
    /// `0` means unbounded. Default `worker_parallelism * 4`.
    /// Consumed by the PR discovery step; schema owned here.
    pub max_reviews_per_tick: u32,
    /// Maximum number of pages to follow during paginated API
    /// discovery. Default 20.
    pub discovery_max_pages: u32,
    /// Reserved: parsed and validated but not consumed by any daemon
    /// code path.
    pub scheduler_lease_ttl_seconds: u64,
    /// TTL in seconds for the per-repo worker lease enforced by
    /// `Pool::admit` across the host. Bounds the worst-case leak
    /// when a worker panics between acquire and the RAII Drop of
    /// the `LeaseGuard`. Default 600. The bounded
    /// single-host-concurrency contract relies on this lease to
    /// keep overlapping cron ticks from exceeding
    /// `worker_parallelism`.
    pub worker_lease_ttl_seconds: u64,
    /// Reserved: parsed and validated but not consumed by any daemon
    /// code path.
    pub scheduler_transaction_budget_ms: u64,
    /// Timeout in seconds for graceful worker drain on shutdown.
    /// Default 30.
    pub drain_timeout_seconds: u64,
    /// Maximum time in milliseconds to wait for a semaphore permit
    /// before returning PoolSaturated. Default 5000.
    pub backpressure_budget_ms: u64,
    /// Number of consecutive infrastructure failures before the circuit
    /// opens. Default 3.
    pub circuit_failure_threshold: u32,
    /// Backoff stages in seconds for the circuit breaker.
    /// Reserved: parsed and validated (non-empty, entries > 0)
    /// but read by no admission path; retry timing comes from
    /// `circuit_open_interval_seconds` alone. Default [30, 120, 600].
    pub circuit_backoff_seconds: Vec<u64>,
    /// Seconds after which an open circuit transitions to half-open for
    /// a probe. Default 1800 (30 min).
    pub circuit_open_interval_seconds: u64,
    /// Maximum seconds a circuit can remain open before the work is
    /// escalated to NeedsAttention. Default 86400 (24h).
    pub circuit_max_degraded_seconds: u64,
    /// Root directory for daemon-owned repository storage (bare mirrors
    /// and disposable worktrees). Defaults to `<state_dir>/repos`.
    /// Must not be a symlink and must use mode 0700.
    pub repo_storage_root: PathBuf,
    /// The authoritative OCI sandbox section. `Some` for every
    /// loaded config except the in-process review engine, which
    /// never executes the sandbox worker.
    pub sandbox: Option<SandboxConfig>,
    /// Review configuration. `None` = block absent = disabled;
    /// `Some` = the operator declared a `review:` section (its
    /// presence enables review). The `autoreview`
    /// GitHub label is reserved but inert — no daemon code
    /// polls it and PR eligibility never requires it.
    pub review: Option<ReviewConfig>,
    /// LLM engine settings resolved from `CADUCEUS_LLM_*` env
    /// vars. Never part of the YAML schema.
    #[serde(skip)]
    pub llm: LlmConfig,
}

/// LLM engine configuration.
///
/// Env-only by design: `CADUCEUS_LLM_MODEL` is required for the
/// in-process engine (no silent default model),
/// `CADUCEUS_LLM_API_KEY` stays out of YAML, worker env, and logs
/// (`Debug` redacts it; `scrub` redacts assignments). Load reads
/// these permissively — a missing model does not fail load;
/// `doctor --config-check` warns instead.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct LlmConfig {
    /// `$CADUCEUS_LLM_BASE_URL` — optional at load; the in-process
    /// engine treats `None` as NotConfigured/terminal (no
    /// silent public-provider default).
    pub base_url: Option<String>,
    /// `$CADUCEUS_LLM_MODEL` — required by the in-process engine
    /// (no silent default); config load does not enforce.
    pub model: Option<String>,
    /// `$CADUCEUS_LLM_MODEL_VERIFIER` — optional override;
    /// falls back to `model`. No synth override in v1.
    pub verifier_model: Option<String>,
    /// `$CADUCEUS_LLM_API_KEY` — secret; never Debug-printed,
    /// never serialised, hard-denied from worker env.
    pub api_key: Option<String>,
}

impl std::fmt::Debug for LlmConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LlmConfig")
            .field("base_url", &self.base_url)
            .field("model", &self.model)
            .field("verifier_model", &self.verifier_model)
            .field("api_key", &self.api_key.as_ref().map(|_| "<redacted>"))
            .finish()
    }
}

/// Longest legal model id, in characters: real registry ids
/// (hosted, vendor-prefixed, local-server names) are token-shaped
/// and stay far below this; longer values are paste accidents.
const MAX_MODEL_ID_CHARS: usize = 256;

/// Shape gate for a present model id: no whitespace
/// or control characters, at most [`MAX_MODEL_ID_CHARS`] characters.
/// Charset-permissive beyond that — provider id variance (slashes,
/// colons, dots, underscores, hypothetical unicode local names) is
/// admitted; existence is the provider's or `doctor --llm-probe`'s
/// call, never load's. `field` names the value in the message
/// (`llm.model` / `llm.verifier_model`) for the accumulated-error
/// load surface.
fn validate_model_shape(field: &str, value: &str) -> Result<(), String> {
    if value.chars().count() > MAX_MODEL_ID_CHARS
        || value.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return Err(format!(
            "{field} must not contain whitespace or control characters and must be at most {MAX_MODEL_ID_CHARS} characters"
        ));
    }
    Ok(())
}

impl LlmConfig {
    /// Resolve from the captured [`RawEnv`] snapshot. Permissive:
    /// values are stored trimmed; empty/whitespace-only
    /// values normalise to `None`. No URL validation here — the
    /// client validates `base_url` when it consumes it.
    /// Model shape is gated separately (`Config::from_raw` load +
    /// the `require_*` engine-entry riders); this constructor
    /// stays infallible.
    pub fn from_raw_env(env: &RawEnv) -> Self {
        let clean = |v: &Option<String>| {
            v.as_ref()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        };
        let llm = Self {
            base_url: clean(&env.caduceus_llm_base_url),
            model: clean(&env.caduceus_llm_model),
            verifier_model: clean(&env.caduceus_llm_model_verifier),
            api_key: clean(&env.caduceus_llm_api_key),
        };
        // Register the resolved key value so `scrub`/`redact`
        // catch bare echoes, not just `NAME=value` shapes.
        if let Some(api_key) = &llm.api_key {
            crate::infra::error::register_secret_value(api_key);
        }
        // Distinct worker key: a dedicated OCI credential must scrub
        // even when it differs from the host `CADUCEUS_LLM_API_KEY`.
        if let Some(worker_key) = clean(&env.caduceus_worker_llm_api_key) {
            crate::infra::error::register_secret_value(&worker_key);
        }
        llm
    }

    /// Verifier model, falling back to the base model.
    #[doc(hidden)]
    pub fn model_for_verifier(&self) -> Option<&str> {
        self.verifier_model.as_deref().or(self.model.as_deref())
    }

    /// Engine-entrypoint enforcement (load/doctor must not
    /// hard-fail on `None`). A present but malformed value also
    /// fails here, so hand-built configs that bypass `from_raw`
    /// still surface Terminal at engine entry instead of as an
    /// opaque provider error.
    pub fn require_model(&self) -> CaduceusResult<&str> {
        let model = self.model.as_deref().ok_or_else(|| {
            CaduceusError::Config(
                "CADUCEUS_LLM_MODEL is required for the 3.0 in-process engine (no default model)"
                    .to_string(),
            )
        })?;
        validate_model_shape("llm.model", model).map_err(CaduceusError::Config)?;
        Ok(model)
    }

    /// Verifier model at engine entry: the override when set, else
    /// the base model, shape-gated like
    /// [`Self::require_model`] — a shape error names
    /// the field the resolved value actually came from.
    pub fn require_verifier_model(&self) -> CaduceusResult<&str> {
        match (&self.verifier_model, &self.model) {
            (Some(verifier_model), _) => {
                validate_model_shape("llm.verifier_model", verifier_model)
                    .map_err(CaduceusError::Config)?;
                Ok(verifier_model.as_str())
            }
            (None, Some(model)) => {
                validate_model_shape("llm.model", model).map_err(CaduceusError::Config)?;
                Ok(model.as_str())
            }
            (None, None) => Err(CaduceusError::Config(
                "a verifier model is required for the 3.0 in-process engine (set the verifier model or the base LLM model)"
                    .to_string(),
            )),
        }
    }
}

/// Reject explicit YAML `null` on operator-critical optional keys so
/// `watched_repos: null` cannot silently switch to discover-all or
/// clear an allowlist; omitting the key still takes `#[serde(default)]`.
pub(crate) fn de_reject_null<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: serde::de::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer)?
        .ok_or_else(|| {
            serde::de::Error::custom(
                "explicit null is not allowed for this key; omit the key to use the default",
            )
        })
        .map(Some)
}

/// Presence-tracking deserializer for removed-key carriers:
/// absent stays `None` (via `#[serde(default)]` at the field), while
/// an explicitly present key maps to `Some(...)` even when its value
/// is null. Plain `Option<Option<T>>` cannot express this in YAML,
/// where a null collapses the outer option.
fn de_presence_option<'de, D, T>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    D: serde::de::Deserializer<'de>,
    T: Deserialize<'de>,
{
    struct PresenceVisitor<T>(std::marker::PhantomData<T>);
    impl<'de, T: Deserialize<'de>> serde::de::Visitor<'de> for PresenceVisitor<T> {
        type Value = Option<Option<T>>;
        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("an optional value that records key presence")
        }
        fn visit_none<E: serde::de::Error>(self) -> Result<Self::Value, E> {
            Ok(Some(None))
        }
        fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
            Ok(Some(None))
        }
        fn visit_some<D2: serde::de::Deserializer<'de>>(
            self,
            deserializer: D2,
        ) -> Result<Self::Value, D2::Error> {
            T::deserialize(deserializer).map(|v| Some(Some(v)))
        }
    }
    deserializer.deserialize_option(PresenceVisitor(std::marker::PhantomData))
}

/// Presence-preserving deserializer for `review:`: an omitted key
/// stays `None`, while an explicitly present key — including a
/// bare `review:` whose YAML value is null — maps to `Some` of the
/// default block, because presence enables review.
fn de_presence_default_option<'de, D>(deserializer: D) -> Result<Option<RawReviewConfig>, D::Error>
where
    D: serde::de::Deserializer<'de>,
{
    struct PresenceVisitor;
    impl<'de> serde::de::Visitor<'de> for PresenceVisitor {
        type Value = Option<RawReviewConfig>;
        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("an optional review block that records key presence")
        }
        fn visit_none<E: serde::de::Error>(self) -> Result<Self::Value, E> {
            Ok(Some(RawReviewConfig::default()))
        }
        fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
            Ok(Some(RawReviewConfig::default()))
        }
        fn visit_some<D2: serde::de::Deserializer<'de>>(
            self,
            deserializer: D2,
        ) -> Result<Self::Value, D2::Error> {
            RawReviewConfig::deserialize(deserializer).map(Some)
        }
    }
    deserializer.deserialize_option(PresenceVisitor)
}

/// Presence-preserving deserializer for `github_app:`: an omitted key
/// stays `None`, while an explicitly present key — including a bare
/// `github_app:` whose YAML value is null — maps to `Some` of the
/// default block so `from_raw` can reject it instead of falling
/// through to the PAT chain.
fn de_presence_github_app<'de, D>(deserializer: D) -> Result<Option<RawGitHubAppConfig>, D::Error>
where
    D: serde::de::Deserializer<'de>,
{
    struct PresenceVisitor;
    impl<'de> serde::de::Visitor<'de> for PresenceVisitor {
        type Value = Option<RawGitHubAppConfig>;
        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("an optional github_app block that records key presence")
        }
        fn visit_none<E: serde::de::Error>(self) -> Result<Self::Value, E> {
            Ok(Some(RawGitHubAppConfig::default()))
        }
        fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
            Ok(Some(RawGitHubAppConfig::default()))
        }
        fn visit_some<D2: serde::de::Deserializer<'de>>(
            self,
            deserializer: D2,
        ) -> Result<Self::Value, D2::Error> {
            RawGitHubAppConfig::deserialize(deserializer).map(Some)
        }
    }
    deserializer.deserialize_option(PresenceVisitor)
}

/// Whether `days` can be subtracted from a `chrono` instant without
/// wrapping or overflowing. Used at the config/CLI GC boundary.
pub fn worktree_gc_days_supported(days: u64) -> bool {
    i64::try_from(days)
        .ok()
        .and_then(chrono::Duration::try_days)
        .and_then(|d| chrono::Utc::now().checked_sub_signed(d))
        .is_some()
}

/// Loose deserialisation layer used to read the YAML before the source
/// path is known. All fields are optional here so the daemon can fill
/// in defaults after the load context is available. Conversion to
/// [`Config`] runs every validation.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RawConfig {
    #[serde(default, deserialize_with = "de_reject_null")]
    pub poll_interval_seconds: Option<u64>,
    #[serde(default, deserialize_with = "de_reject_null")]
    pub state_dir: Option<PathBuf>,
    #[serde(default, deserialize_with = "de_reject_null")]
    pub state_backend: Option<String>,
    #[serde(default, deserialize_with = "de_reject_null")]
    pub log_path: Option<PathBuf>,
    pub log_max_bytes: Option<u64>,
    pub log_keep_files: Option<u32>,
    #[serde(default, deserialize_with = "de_reject_null")]
    pub watched_repos: Option<Vec<String>>,
    pub run_timeout_seconds: Option<u64>,
    pub http_timeout_seconds: Option<u64>,
    pub git_timeout_seconds: Option<u64>,
    pub transcript_max_bytes: Option<u64>,
    pub run_retention_days: Option<u64>,
    pub review_history_retention_days: Option<u64>,
    pub run_artifact_bytes_ceiling: Option<u64>,
    pub capture_bytes_ceiling: Option<u64>,
    pub oci_run_bytes_ceiling: Option<u64>,
    pub attic_bytes_ceiling: Option<u64>,
    pub stale_run_hours: Option<u64>,
    pub worktree_gc_older_than_days: Option<u64>,
    pub worktree_gc_disabled: Option<bool>,
    #[serde(default, deserialize_with = "de_reject_null")]
    pub max_attempts_per_review: Option<u32>,
    pub retry_backoff_seconds: Option<u64>,
    #[serde(default, deserialize_with = "de_reject_null")]
    pub feedback_author_allowlist: Option<Vec<String>>,
    #[serde(default, deserialize_with = "de_reject_null")]
    pub comment_forbidden_strings: Option<Vec<String>>,
    /// Deleted YAML token rung: retained only so a
    /// config still carrying the key fails load with the
    /// security guidance message instead of a generic error.
    /// Presence includes null and empty values; the value is
    /// never read as a credential.
    #[serde(default, deserialize_with = "de_presence_option")]
    pub github_token: Option<Option<String>>,
    /// Presence-preserving: a bare `github_app:` (YAML null) is
    /// present and fails validation instead of disabling App auth.
    #[serde(default, deserialize_with = "de_presence_github_app")]
    pub github_app: Option<RawGitHubAppConfig>,
    #[serde(default, deserialize_with = "de_reject_null")]
    pub api_base: Option<String>,
    #[serde(default, deserialize_with = "de_reject_null")]
    pub dry_run: Option<bool>,
    #[serde(default, deserialize_with = "de_reject_null")]
    pub worker_parallelism: Option<u32>,
    #[serde(default, deserialize_with = "de_reject_null")]
    pub per_repo_parallelism: Option<u32>,
    pub max_reviews_per_tick: Option<u32>,
    #[serde(default, deserialize_with = "de_reject_null")]
    pub discovery_max_pages: Option<u32>,
    pub scheduler_lease_ttl_seconds: Option<u64>,
    pub worker_lease_ttl_seconds: Option<u64>,
    pub scheduler_transaction_budget_ms: Option<u64>,
    pub drain_timeout_seconds: Option<u64>,
    pub backpressure_budget_ms: Option<u64>,
    pub circuit_failure_threshold: Option<u32>,
    pub circuit_backoff_seconds: Option<Vec<u64>>,
    pub circuit_open_interval_seconds: Option<u64>,
    pub circuit_max_degraded_seconds: Option<u64>,
    #[serde(default, deserialize_with = "de_reject_null")]
    pub repo_storage_root: Option<PathBuf>,

    /// Optional in the raw layer — absent means `Config.sandbox` is
    /// `None` (valid only for the in-process review engine).
    #[serde(default, deserialize_with = "de_reject_null")]
    pub sandbox: Option<RawSandboxConfig>,
    /// Optional in the raw layer — absent means `Config.review`
    /// is `None` (review disabled); a bare `review:` counts as
    /// present and resolves to the default block.
    #[serde(default, deserialize_with = "de_presence_default_option")]
    pub review: Option<RawReviewConfig>,
}

/// Load context — used to resolve paths when the raw layer leaves
/// them blank. The full env-aware loader
/// uses this struct as the seam between parsing and resolution.
#[derive(Clone, Debug, Default)]
pub struct LoadContext {
    pub env: RawEnv,
}

/// Snapshot of the env variables the config resolver reads. Captured
/// so tests can drive resolution deterministically without mutating
/// the process environment.
#[derive(Clone, Debug, Default)]
pub struct RawEnv {
    pub caduceus_config: Option<String>,
    pub caduceus_dry_run: Option<String>,
    pub caduceus_llm_base_url: Option<String>,
    pub caduceus_llm_model: Option<String>,
    pub caduceus_llm_api_key: Option<String>,
    pub caduceus_llm_model_verifier: Option<String>,
    pub caduceus_worker_llm_api_key: Option<String>,
}

impl RawEnv {
    /// Capture the configuration-related environment variables from the
    /// OS process. This is the production entry point; tests use the
    /// struct literal or the `RawEnv::default` constructor.
    pub fn from_process_env() -> Self {
        Self {
            caduceus_config: std::env::var_os("CADUCEUS_CONFIG")
                .map(|v| v.to_string_lossy().to_string()),
            caduceus_dry_run: std::env::var_os("CADUCEUS_DRY_RUN")
                .map(|v| v.to_string_lossy().to_string()),
            caduceus_llm_base_url: std::env::var_os("CADUCEUS_LLM_BASE_URL")
                .map(|v| v.to_string_lossy().to_string()),
            caduceus_llm_model: std::env::var_os("CADUCEUS_LLM_MODEL")
                .map(|v| v.to_string_lossy().to_string()),
            caduceus_llm_api_key: std::env::var_os("CADUCEUS_LLM_API_KEY")
                .map(|v| v.to_string_lossy().to_string()),
            caduceus_llm_model_verifier: std::env::var_os("CADUCEUS_LLM_MODEL_VERIFIER")
                .map(|v| v.to_string_lossy().to_string()),
            caduceus_worker_llm_api_key: std::env::var_os("CADUCEUS_WORKER_LLM_API_KEY")
                .map(|v| v.to_string_lossy().to_string()),
        }
    }
}

/// What action [`setup_config`] performed.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SetupAction {
    /// A new configuration file was created.
    Created,
    /// No action taken (dry-run or config already present).
    Skipped,
}

/// Report from [`setup_config`].
#[derive(Clone, Debug)]
pub struct SetupReport {
    /// Path to the configuration file.
    pub path: PathBuf,
    /// What was done.
    pub action: SetupAction,
    /// The mode the file has (0o600 for new files, existing mode otherwise).
    pub mode: u32,
}

/// Generate minimal non-secret configuration atomically.
///
/// Writes a standalone `config.yaml` under `config_dir`. Refuses when
/// `$CADUCEUS_CONFIG` is set because that env var targets a specific
/// authoritative path. An existing file is left untouched. Creates
/// `config_dir` (including parents) when it does not exist yet.
///
/// Uses [`crate::infra::install::atomic_write_0600`] (randomized temp
/// name with `create_new`, mode `0600`, `sync_all`, atomic rename).
pub fn setup_config(config_dir: &Path, dry_run: bool) -> CaduceusResult<SetupReport> {
    let report = setup_config_silent(config_dir, dry_run)?;
    if dry_run {
        let action = if report.path.is_file() {
            "leave existing"
        } else {
            "create"
        };
        println!(
            "caduceus setup: dry-run, would {action} {}",
            report.path.display(),
        );
    }
    Ok(report)
}

/// Same contract as [`setup_config`] without printing the dry-run line, so the
/// CLI can format it through `crate::ui`.
pub fn setup_config_silent(config_dir: &Path, dry_run: bool) -> CaduceusResult<SetupReport> {
    if std::env::var_os("CADUCEUS_CONFIG").is_some() {
        return Err(CaduceusError::Config(
            "refusing to generate config when CADUCEUS_CONFIG is set".to_string(),
        ));
    }

    let config_path = config_dir.join("config.yaml");

    if dry_run {
        return Ok(SetupReport {
            path: config_path,
            action: SetupAction::Skipped,
            mode: 0o600,
        });
    }

    // An existing configuration is authoritative: never overwrite it.
    if config_path.is_file() {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&config_path)
            .ok()
            .map(|m| m.permissions().mode() & 0o777)
            .unwrap_or(0o600);
        return Ok(SetupReport {
            path: config_path,
            action: SetupAction::Skipped,
            mode,
        });
    }

    let yaml_body = r#"# Caduceus configuration — generated by `caduceus setup`
#
# Only non-secret fields are stored here; secrets use environment variables
# (CADUCEUS_GITHUB_TOKEN, GITHUB_TOKEN, gh auth). The default `in_process`
# review engine reads CADUCEUS_LLM_BASE_URL, CADUCEUS_LLM_MODEL, and
# CADUCEUS_LLM_API_KEY (optional CADUCEUS_LLM_MODEL_VERIFIER) from the
# environment, never YAML.
# Optional GitHub App auth (per-installation tokens, posting as the app):
# github_app:
#   app_id: 1234567
#   private_key_path: /path/to/app-private-key.pem
#   # xor: private_key_env: CADUCEUS_GITHUB_APP_PRIVATE_KEY
#   # installation_id: 123456789  # optional pin; resolved per-owner when absent
---
poll_interval_seconds: 120
# Presence enables PR review. The default `in_process` engine runs
# inside the daemon and needs no `sandbox:` block. Set `engine: oci`
# only together with a digest-pinned `sandbox:` block (below).
review:
  engine: in_process
#
# Optional OCI engine (only with `review.engine: oci`):
# sandbox:
#   image: ghcr.io/jrpbuilds/caduceus-worker@sha256:f2bf8aa303bfff31701d46f934fe2de7a3be95649aed1edbc9dd6fb3b0db3e05
"#;

    // The config dir may not exist yet on a fresh standalone install.
    std::fs::create_dir_all(config_dir)
        .map_err(|e| CaduceusError::Config(format!("failed to create config directory: {e}")))?;

    crate::infra::install::atomic_write_0600(&config_path, yaml_body.as_bytes())
        .map_err(|e| CaduceusError::Config(format!("failed to write config atomically: {e}")))?;

    Ok(SetupReport {
        path: config_path,
        action: SetupAction::Created,
        mode: 0o600,
    })
}

impl Config {
    /// Construct a validated [`Config`] from the supplied raw layer.
    ///
    /// Validates every field, rejects credential names in the allowlist
    /// and YAML `github_token` entries, and resolves defaults from the
    /// captured environment in `ctx`.
    pub fn from_raw(raw: RawConfig, ctx: &LoadContext) -> CaduceusResult<Self> {
        let mut errors: Vec<String> = Vec::new();

        if raw.github_token.is_some() {
            errors.push(GITHUB_TOKEN_RUNG_REMOVED_MESSAGE.to_string());
        }

        let github_app = match raw.github_app.as_ref() {
            None => None,
            Some(raw_app) => match GitHubAppConfig::from_raw(raw_app) {
                Ok(cfg) => Some(cfg),
                Err(errs) => {
                    errors.extend(errs);
                    None
                }
            },
        };

        let poll_interval_seconds = raw
            .poll_interval_seconds
            .unwrap_or(DEFAULT_POLL_INTERVAL_SECONDS);
        if poll_interval_seconds == 0 {
            errors.push("poll_interval_seconds must be > 0".to_string());
        }

        let state_dir = match raw.state_dir {
            Some(p) => expand_leading_tilde(p),
            None => default_state_dir(),
        };
        validate_secure_path(&state_dir, "state_dir", &mut errors);

        let state_backend = raw
            .state_backend
            .unwrap_or_else(|| DEFAULT_STATE_BACKEND.to_string());
        if state_backend != "json" && state_backend != "sqlite" {
            errors.push(format!(
                "state_backend must be 'json' or 'sqlite', got: {state_backend}"
            ));
        }

        let repo_storage_root = match raw.repo_storage_root {
            Some(p) => expand_leading_tilde(p),
            None => state_dir.join(DEFAULT_REPO_STORAGE_ROOT),
        };
        validate_repo_storage_root(&repo_storage_root, &mut errors);

        let log_path = match raw.log_path {
            Some(p) => expand_leading_tilde(p),
            None => state_dir.join("processor.log"),
        };
        if log_path.as_os_str().is_empty() || !log_path.is_absolute() {
            errors.push(format!(
                "log_path must be an absolute path: {}",
                log_path.display()
            ));
        }
        let log_max_bytes = raw.log_max_bytes.unwrap_or(DEFAULT_LOG_MAX_BYTES);
        let log_keep_files = raw.log_keep_files.unwrap_or(DEFAULT_LOG_KEEP_FILES);
        if log_keep_files > MAX_LOG_KEEP_FILES {
            errors.push(format!(
                "log_keep_files must be <= {MAX_LOG_KEEP_FILES} (0 disables rotation), got: {log_keep_files}"
            ));
        }
        if log_max_bytes > 0 && log_max_bytes < MIN_LOG_MAX_BYTES {
            errors.push(format!(
                "log_max_bytes must be 0 (disable rotation) or >= {MIN_LOG_MAX_BYTES}, got: {log_max_bytes}"
            ));
        }

        // Derived default clone root (not configurable in YAML).
        let workdir_base = default_workdir_base();

        let watched_repos = raw.watched_repos.unwrap_or_default();
        validate_watched_repos(&watched_repos, &mut errors);

        let run_timeout_seconds = raw
            .run_timeout_seconds
            .unwrap_or(DEFAULT_RUN_TIMEOUT_SECONDS);
        if run_timeout_seconds == 0 {
            errors.push("run_timeout_seconds must be > 0".to_string());
        }
        let http_timeout_seconds = raw
            .http_timeout_seconds
            .unwrap_or(DEFAULT_HTTP_TIMEOUT_SECONDS);
        if http_timeout_seconds == 0 {
            errors.push("http_timeout_seconds must be > 0".to_string());
        }
        let git_timeout_seconds = raw
            .git_timeout_seconds
            .unwrap_or(DEFAULT_GIT_TIMEOUT_SECONDS);
        if git_timeout_seconds == 0 {
            errors.push("git_timeout_seconds must be > 0".to_string());
        }

        let transcript_max_bytes = raw
            .transcript_max_bytes
            .unwrap_or(DEFAULT_TRANSCRIPT_MAX_BYTES);
        if transcript_max_bytes == 0 {
            errors.push("transcript_max_bytes must be > 0".to_string());
        }

        let run_retention_days = raw.run_retention_days.unwrap_or(DEFAULT_RUN_RETENTION_DAYS);
        if run_retention_days == 0 {
            errors.push("run_retention_days must be > 0".to_string());
        }
        let review_history_retention_days = raw
            .review_history_retention_days
            .unwrap_or(DEFAULT_REVIEW_HISTORY_RETENTION_DAYS);
        if review_history_retention_days == 0 {
            errors.push("review_history_retention_days must be > 0".to_string());
        }
        // Byte ceilings: 0 is the explicit opt-out (age window
        // only); every positive value is accepted as-is.
        let run_artifact_bytes_ceiling = raw
            .run_artifact_bytes_ceiling
            .unwrap_or(DEFAULT_RUN_ARTIFACT_BYTES_CEILING);
        let capture_bytes_ceiling = raw
            .capture_bytes_ceiling
            .unwrap_or(DEFAULT_CAPTURE_BYTES_CEILING);
        let oci_run_bytes_ceiling = raw
            .oci_run_bytes_ceiling
            .unwrap_or(DEFAULT_OCI_RUN_BYTES_CEILING);
        let attic_bytes_ceiling = raw
            .attic_bytes_ceiling
            .unwrap_or(DEFAULT_ATTIC_BYTES_CEILING);
        let stale_run_hours = raw.stale_run_hours.unwrap_or(DEFAULT_STALE_RUN_HOURS);
        if stale_run_hours == 0 {
            errors.push("stale_run_hours must be > 0".to_string());
        }
        let worktree_gc_older_than_days = raw
            .worktree_gc_older_than_days
            .unwrap_or(DEFAULT_WORKTREE_GC_OLDER_THAN_DAYS);
        if worktree_gc_older_than_days == 0 {
            errors.push("worktree_gc_older_than_days must be > 0".to_string());
        } else if !worktree_gc_days_supported(worktree_gc_older_than_days) {
            errors.push("worktree_gc_older_than_days is outside the supported range".to_string());
        }
        let worktree_gc_disabled = raw
            .worktree_gc_disabled
            .unwrap_or(DEFAULT_WORKTREE_GC_DISABLED);
        let max_attempts_per_review = raw
            .max_attempts_per_review
            .unwrap_or(DEFAULT_MAX_ATTEMPTS_PER_REVIEW);
        if max_attempts_per_review == 0 {
            errors.push("max_attempts_per_review must be > 0".to_string());
        }
        let retry_backoff_seconds = raw
            .retry_backoff_seconds
            .unwrap_or(DEFAULT_RETRY_BACKOFF_SECONDS);
        if retry_backoff_seconds == 0 {
            errors.push("retry_backoff_seconds must be > 0".to_string());
        }

        let feedback_author_allowlist = raw.feedback_author_allowlist.unwrap_or_default();
        validate_feedback_author_allowlist(&feedback_author_allowlist, &mut errors);

        let comment_forbidden_strings = raw.comment_forbidden_strings.unwrap_or_default();

        validate_comment_forbidden_strings(&comment_forbidden_strings, &mut errors);

        let api_base = raw.api_base.unwrap_or_else(|| DEFAULT_API_BASE.to_string());
        if let Err(err) = validate_api_base(&api_base) {
            errors.push(err);
        }

        let discovery_max_pages = raw
            .discovery_max_pages
            .unwrap_or(DEFAULT_DISCOVERY_MAX_PAGES);
        if discovery_max_pages == 0 || discovery_max_pages > MAX_DISCOVERY_MAX_PAGES {
            errors.push(format!(
                "discovery_max_pages must be > 0 and <= {MAX_DISCOVERY_MAX_PAGES}, got {discovery_max_pages}"
            ));
        }

        // Sandbox section. The `sandbox:` section is REQUIRED with a
        // valid `sandbox.image` unless `review.engine` resolves
        // in-process (the shipped default): an absent engine key
        // inside a present block resolves `in_process`, matching the
        // resolver below. Only an explicit `oci` engine keeps the
        // requirement inside a present block, and with no `review:`
        // block at all the requirement stands.
        let engine_in_process = raw.review.is_some()
            && matches!(
                raw.review.as_ref().and_then(|ar| ar.engine.as_deref()),
                None | Some("in_process")
            );
        let sandbox = match raw.sandbox {
            None => {
                if !engine_in_process {
                    errors.push(
                        "`sandbox:` section with a valid `sandbox.image` \
                         (name@sha256:<64 hex>) is required (the in-process \
                         review engine is the only exemption)"
                            .to_string(),
                    );
                }
                None
            }
            Some(raw_sb) => Some(resolve_sandbox(raw_sb, &ctx.env, &mut errors)),
        };

        // The App private-key env var must never be worker-visible
        // through sandbox.pass_env. Conventional credential names
        // are already refused by the pass_env deny validation, but
        // a custom configured name (e.g. MY_APP_PEM) is not in the
        // static deny lists and would be forwarded verbatim into
        // the worker container, so reject the pairing at load.
        if let Some(name) = github_app
            .as_ref()
            .and_then(|app| app.private_key_env.as_deref())
        {
            if let Some(sb) = sandbox.as_ref() {
                if sb.pass_env.iter().any(|entry| entry == name) {
                    errors.push(format!(
                        "github_app.private_key_env {name:?} is denied from worker environments"
                    ));
                }
            }
        }

        // Review config. Absent block ⇒ disabled.
        // Resolution order: block first, then the OCI-required check, so
        // an enabled config missing its sandbox fails with the
        // required change named before any other surface reads it.
        let mut review = raw.review.map(|raw_ar| {
            let rerun_command = raw_ar
                .rerun_command
                .unwrap_or_else(|| DEFAULT_RERUN_COMMAND.to_string());
            // Validation: the command must be a
            // non-empty slash command. The `/` prefix mirrors the
            // slash-command convention and prevents an operator from
            // setting a bare word (`review`) that would match inside
            // prose. No length cap and no forbidden-char check: the
            // matcher normalizes whitespace, any other char is fine.
            if rerun_command.is_empty() {
                errors.push("review.rerun_command must not be empty".to_string());
            }
            if !rerun_command.starts_with('/') {
                errors.push(
                    "review.rerun_command must start with '/' (e.g. /caduceus review)".to_string(),
                );
            }
            // Fork trust policy: resolve the
            // per-repo opt-in list. Absent block => None (default
            // OFF, default behaviour). Every slug must be
            // `owner/repo` shaped AND already listed in
            // `watched_repos` — an operator cannot opt a repo into
            // fork review the daemon never polls.
            let fork_policy = raw_ar.fork_policy.map(|raw_fp| {
                let allow_fork_prs = raw_fp.allow_fork_prs.unwrap_or_default();
                for slug in &allow_fork_prs {
                    let well_formed = slug
                        .split_once('/')
                        .map(|(owner, repo)| !owner.is_empty() && !repo.is_empty())
                        .unwrap_or(false);
                    if !well_formed {
                        errors.push(format!(
                            "review.fork_policy.allow_fork_prs lists malformed slug \
                             '{slug}' (expected owner/repo)"
                        ));
                    } else if !watched_repos.iter().any(|w| w == slug) {
                        errors.push(format!(
                            "review.fork_policy.allow_fork_prs lists '{slug}' which \
                             is not in watched_repos"
                        ));
                    }
                }
                ForkPolicy { allow_fork_prs }
            });
            // Publication mode: how each review
            // generation reaches the PR. Absent key => `Update`
            // (zero behavior change until opted in — same
            // default-preserving pattern as `fork_policy`); an
            // unknown value is a HARD error (the lesson —
            // never silently default). The placeholder keeps the
            // literal constructible; the errors vec fails the load
            // below.
            let publication_mode = match raw_ar.publication_mode.as_deref() {
                None | Some("update") => PublicationMode::Update,
                Some("new_comment") => PublicationMode::NewComment,
                Some("update_notify_on_change") => PublicationMode::UpdateNotifyOnChange,
                Some(other) => {
                    errors.push(format!(
                        "review.publication_mode: unknown value '{other}' \
                         (expected 'update', 'new_comment', or \
                         'update_notify_on_change')"
                    ));
                    PublicationMode::Update
                }
            };
            let engine = match raw_ar.engine.as_deref() {
                None | Some("in_process") => ReviewEngine::InProcess,
                Some("oci") => ReviewEngine::Oci,
                Some(other) => {
                    errors.push(format!(
                        "review.engine: unknown value '{other}' \
                         (expected 'oci' or 'in_process')"
                    ));
                    ReviewEngine::InProcess
                }
            };
            // Gate mode: absent key => `SeverityVerdict`; the wire
            // names come from `GateMode::parse_wire` so config, the
            // OCI envelope, and capture coherence share one mapping.
            // An unknown value is a HARD error, never a silent default.
            let gate_mode = match raw_ar.gate_mode.as_deref() {
                None => GateMode::default(),
                Some(value) => match GateMode::parse_wire(value) {
                    Some(mode) => mode,
                    None => {
                        errors.push(format!(
                            "review.gate_mode: unknown value '{value}' \
                             (expected 'severity_verdict' or 'confidence_bands')"
                        ));
                        GateMode::default()
                    }
                },
            };
            // Display threshold: absent = the low
            // default 40 (Medium and above — gate-decided
            // findings are all ≥40, so only rare gate-exempt
            // sub-40 rows collapse, count + expand retained);
            // present must fit the 0..=100 percent scale.
            let min_display_confidence = match raw_ar.min_display_confidence {
                None => Some(40),
                Some(v) => match u8::try_from(v) {
                    Ok(v) if v <= 100 => Some(v),
                    _ => {
                        errors.push(format!(
                            "review.min_display_confidence: {v} out of range (expected 0..=100)"
                        ));
                        Some(40)
                    }
                },
            };
            let merge_poll_interval_seconds = raw_ar
                .merge_poll_interval_seconds
                .unwrap_or(DEFAULT_MERGE_POLL_INTERVAL_SECONDS);
            if merge_poll_interval_seconds == 0 {
                errors.push("review.merge_poll_interval_seconds must be > 0".to_string());
            }
            let budget_preset = match raw_ar.budget_preset.as_deref() {
                None | Some("recommended") => BudgetPreset::Recommended,
                Some("frugal") => BudgetPreset::Frugal,
                Some("expert") => BudgetPreset::Expert,
                Some(other) => {
                    errors.push(format!(
                        "review.budget_preset: unknown value '{other}' \
                         (expected 'recommended', 'frugal' or 'expert')"
                    ));
                    BudgetPreset::Recommended
                }
            };
            let limits = match raw_ar.limits {
                None => ExpertLimits::default(),
                Some(raw_limits) => {
                    if budget_preset != BudgetPreset::Expert {
                        errors.push("review.limits requires budget_preset: expert".to_string());
                        ExpertLimits::default()
                    } else {
                        ExpertLimits {
                            rounds: expert_limit_usize(
                                raw_limits.rounds,
                                "rounds",
                                MAX_EXPERT_ROUNDS,
                                &mut errors,
                            ),
                            calls: expert_limit_usize(
                                raw_limits.calls,
                                "calls",
                                MAX_EXPERT_CALLS,
                                &mut errors,
                            ),
                            tokens: expert_limit_positive(
                                raw_limits.tokens,
                                MAX_EXPERT_TOKENS,
                                &mut errors,
                            ),
                            tool_bytes: expert_limit_usize(
                                raw_limits.tool_bytes,
                                "tool_bytes",
                                MAX_EXPERT_TOOL_BYTES,
                                &mut errors,
                            ),
                        }
                    }
                }
            };
            let token_ceiling = raw_ar
                .token_ceiling
                .unwrap_or_else(|| budget_preset.default_token_ceiling());
            if token_ceiling == 0 {
                errors.push("review.token_ceiling must be > 0".to_string());
            }
            let max_changed_files = match raw_ar.max_changed_files {
                None => DEFAULT_MAX_CHANGED_FILES,
                Some(0) => {
                    errors.push("review.max_changed_files must be > 0".to_string());
                    DEFAULT_MAX_CHANGED_FILES
                }
                Some(v) if v > crate::review::engine::prep::MAX_RAW_CHANGED_FILES as u64 => {
                    errors.push(format!(
                        "review.max_changed_files must be <= {}, got {v}",
                        crate::review::engine::prep::MAX_RAW_CHANGED_FILES
                    ));
                    DEFAULT_MAX_CHANGED_FILES
                }
                Some(v) => v as usize,
            };
            // USD ceiling: YAML dollars convert once to
            // integer micro-USD; the accounting itself never
            // touches floats. Rates are standard (undiscounted)
            // manufacturer-list decimal $/Mtok strings parsed
            // exactly to integer nano-USD/Mtok.
            let usd_ceiling_set = raw_ar.usd_ceiling.is_some();
            let show_spend = raw_ar.show_spend.unwrap_or(false);
            // Absent key follows the ceiling, so today's
            // ceiling-gated fetches resolve identically; an
            // explicit value decouples lookup from the governor.
            let usd_pricing_lookup = raw_ar.usd_pricing_lookup.unwrap_or(usd_ceiling_set);
            let usd_ceiling_micro = match raw_ar.usd_ceiling {
                None => None,
                Some(value) if !value.is_finite() || value <= 0.0 => {
                    errors.push("review.usd_ceiling must be finite and > 0".to_string());
                    None
                }
                Some(value) => {
                    let micro = (value * 1_000_000.0).round();
                    if micro < 1.0 || micro > u64::MAX as f64 {
                        errors
                            .push("review.usd_ceiling is outside the supported range".to_string());
                        None
                    } else {
                        Some(micro as u64)
                    }
                }
            };
            let check_conclusions =
                resolve_check_conclusions(raw_ar.check_conclusions, &mut errors);
            let usd_rates =
                resolve_usd_rates(raw_ar.usd_rates, usd_ceiling_set || show_spend, &mut errors);
            let min_reserved = crate::review::engine::finder::MIN_RESERVED_CONTEXT_WINDOW_TOKENS;
            let context_window_tokens = match raw_ar.context_window_tokens {
                None => None,
                Some(0) => Some(0),
                Some(v) if v <= min_reserved => {
                    errors.push(format!(
                        "review.context_window_tokens must be 0 (disable) or > {min_reserved}, got {v}"
                    ));
                    None
                }
                Some(v) => Some(v),
            };
            ReviewConfig {
                instruction: raw_ar.instruction.unwrap_or_default(),
                draft_pull_requests: raw_ar.draft_pull_requests.unwrap_or(false),
                rerun_command,
                fork_policy,
                publication_mode,
                engine,
                gate_mode,
                min_display_confidence,
                // Default ON — skip known-red revisions (pending
                // CI admits; see the field doc).
                require_ci_pass: raw_ar.require_ci_pass.unwrap_or(true),
                // Default ON — cancel reviews whose PR merged.
                cancel_if_merged: raw_ar.cancel_if_merged.unwrap_or(DEFAULT_CANCEL_IF_MERGED),
                // Default OFF — keep spend figures out of public
                // comment text (logs/capture retain them).
                show_spend,
                tool_batching: raw_ar.tool_batching.unwrap_or(true),
                // Default ON so prime-trimmed PRs get unseen-file nudges.
                coverage_token_nudge: raw_ar.coverage_token_nudge.unwrap_or(true),
                saturation_clean_exit_guard: raw_ar.saturation_clean_exit_guard.unwrap_or(false),
                // Default ON — the advisory check lane;
                // opposite polarity to show_spend above.
                checks_enabled: raw_ar.checks_enabled.unwrap_or(true),
                check_conclusions,
                merge_poll_interval_seconds,
                token_ceiling,
                max_changed_files,
                budget_preset,
                limits,
                usd_ceiling_micro,
                usd_pricing_lookup,
                usd_rates,
                usd_rate_sources: std::collections::BTreeMap::new(),
                context_window_tokens,
                discovered_context_windows: std::collections::BTreeMap::new(),
                discovered_context_window_sources: std::collections::BTreeMap::new(),
            }
        });
        // Gateway + registry pricing merge (automatic rates
        // sourcing): cache cards fill models the config
        // override map does not price. Precedence per model:
        // override > fresh gateway fetch > models.dev
        // registry (fetch age ≤7d; older treated absent) >
        // stale gateway cache > unresolved (stale still
        // binds). The startup-fetch leg below touches the
        // network only when resolution would otherwise fail
        // closed; the daemon also refreshes both cache files
        // at loop start and lazily per tick. The cache legs run
        // only when pricing lookup resolved on: with lookup off
        // the cache files stay on disk untouched and hand-written
        // overrides are the only pricing source, so an absent key
        // means ceiling-following uniformly (no stale-card pricing
        // leaking into a ceiling-less daemon).
        if let Some(ar) = review.as_mut() {
            let mut sources: std::collections::BTreeMap<String, UsdRateSource> = ar
                .usd_rates
                .keys()
                .map(|model| (model.clone(), UsdRateSource::Override))
                .collect();
            let now_unix = chrono::Utc::now().timestamp();
            let mut stale_gateway: Option<(std::collections::BTreeMap<String, UsdRates>, i64)> =
                None;
            if ar.usd_pricing_lookup {
                if let Some(cache) = crate::llm::pricing::load_pricing_cache(&state_dir) {
                    let fetched_at_unix = cache.fetched_at_unix;
                    if cache.is_fresh(now_unix) {
                        let source = UsdRateSource::Fetched { fetched_at_unix };
                        for (model, card) in cache.models {
                            ar.usd_rates.entry(model.clone()).or_insert_with(|| {
                                sources.insert(model, source);
                                card
                            });
                        }
                    } else {
                        stale_gateway = Some((cache.models, fetched_at_unix));
                    }
                }
                if let Some(registry_cache) = crate::llm::registry::load_registry_cache(&state_dir)
                {
                    if registry_cache.is_fresh(now_unix) {
                        let llm_now = LlmConfig::from_raw_env(&ctx.env);
                        let wanted: Vec<String> = usd_stage_models(&llm_now)
                            .into_iter()
                            .filter_map(|(_, model)| model.map(str::to_string))
                            .collect();
                        let source = UsdRateSource::Registry {
                            fetched_at_unix: registry_cache.fetched_at_unix,
                        };
                        let index = registry_cache.index();
                        let mut ambiguous: Vec<String> = Vec::new();
                        for model in &wanted {
                            if ar.usd_rates.contains_key(model) {
                                continue;
                            }
                            match index.lookup(model) {
                                crate::llm::registry::RegistryLookup::Hit(card) => {
                                    sources.insert(model.clone(), source);
                                    ar.usd_rates.insert(model.clone(), card);
                                }
                                crate::llm::registry::RegistryLookup::Ambiguous => {
                                    ambiguous.push(model.clone());
                                }
                                crate::llm::registry::RegistryLookup::Miss => {}
                            }
                        }
                        if !ambiguous.is_empty() {
                            tracing::warn!(
                                event = "usd_registry_ambiguous",
                                models = %ambiguous.join(", "),
                                "stage models match multiple registry entries at different \
                                 prices; treated as unresolved (unknown is never priced \
                                 by guessing)"
                            );
                        }
                    }
                }
                if let Some((models, fetched_at_unix)) = stale_gateway {
                    let source = UsdRateSource::Stale { fetched_at_unix };
                    for (model, card) in models {
                        ar.usd_rates.entry(model.clone()).or_insert_with(|| {
                            sources.insert(model, source);
                            card
                        });
                    }
                }
            }
            ar.usd_rate_sources = sources;
            // Hydrate discovered context windows from disk only (no network I/O)
            // regardless of usd_pricing_lookup, never touching usd_rates.
            if ar.context_window_tokens.is_none() {
                if let Some(cache) = crate::llm::pricing::load_context_window_cache(&state_dir) {
                    crate::llm::pricing::apply_context_window_cache(ar, &cache);
                }
                if let Some(registry_cache) = crate::llm::registry::load_registry_cache(&state_dir)
                {
                    let llm_now = LlmConfig::from_raw_env(&ctx.env);
                    let mut wanted: Vec<String> = Vec::new();
                    if let Some(m) = sandbox.as_ref().and_then(|s| s.model.as_deref()) {
                        let m = m.trim();
                        if !m.is_empty() {
                            wanted.push(m.to_string());
                        }
                    }
                    if let Some(m) = llm_now.model.as_deref() {
                        let m = m.trim();
                        if !m.is_empty() && !wanted.iter().any(|w| w == m) {
                            wanted.push(m.to_string());
                        }
                    }
                    if !wanted.is_empty() {
                        crate::llm::registry::maybe_apply_registry_context_windows(
                            ar,
                            &registry_cache,
                            &wanted,
                        );
                    }
                }
            }
        }
        // dry_run is resolved by the env overlay. The raw
        // layer may carry a YAML-supplied hint here for tests; we
        // delegate the merge.
        let dry_run = raw.dry_run.unwrap_or(false);

        // Scheduler dispatch bounds. `worker_parallelism` caps
        // in-flight workers; `0` would build an empty semaphore
        // and stall every admission, so it is rejected at load.
        let worker_parallelism = raw.worker_parallelism.unwrap_or(DEFAULT_WORKER_PARALLELISM);
        if worker_parallelism == 0 {
            errors.push("worker_parallelism must be > 0".to_string());
        } else if worker_parallelism > MAX_WORKER_PARALLELISM {
            errors.push(format!(
                "worker_parallelism must be <= {MAX_WORKER_PARALLELISM}, got {worker_parallelism}"
            ));
        }
        // Per-repo concurrency cap. Default 1 = today's
        // one-worker-per-repo behaviour. Unlike the tick-budget
        // zeros below, `0` has no unbounded meaning here (a repo
        // cap of zero would silently block every worker), so it
        // is rejected at load.
        let per_repo_parallelism = raw
            .per_repo_parallelism
            .unwrap_or(DEFAULT_PER_REPO_PARALLELISM);
        if per_repo_parallelism == 0 {
            errors.push("per_repo_parallelism must be > 0".to_string());
        } else if per_repo_parallelism > MAX_PER_REPO_PARALLELISM {
            errors.push(format!(
                "per_repo_parallelism must be <= {MAX_PER_REPO_PARALLELISM}, got {per_repo_parallelism}"
            ));
        }
        let max_reviews_per_tick = raw
            .max_reviews_per_tick
            .unwrap_or(worker_parallelism.saturating_mul(DEFAULT_MAX_REVIEWS_PER_TICK_MULTIPLIER));

        // Circuit breaker config. Resolved and validated here so a
        // zero/empty value fails config load instead of loading
        // silently.
        let circuit_failure_threshold = raw
            .circuit_failure_threshold
            .unwrap_or(DEFAULT_CIRCUIT_FAILURE_THRESHOLD);
        if circuit_failure_threshold == 0 {
            errors.push("circuit_failure_threshold must be > 0".to_string());
        }
        let circuit_backoff_seconds = raw
            .circuit_backoff_seconds
            .unwrap_or_else(|| DEFAULT_CIRCUIT_BACKOFF_SECONDS.to_vec());
        if circuit_backoff_seconds.is_empty() {
            errors.push("circuit_backoff_seconds must not be empty".to_string());
        } else if circuit_backoff_seconds.contains(&0) {
            errors.push("circuit_backoff_seconds entries must be > 0".to_string());
        }
        let circuit_open_interval_seconds = raw
            .circuit_open_interval_seconds
            .unwrap_or(DEFAULT_CIRCUIT_OPEN_INTERVAL_SECONDS);
        if circuit_open_interval_seconds == 0 {
            errors.push("circuit_open_interval_seconds must be > 0".to_string());
        }
        let circuit_max_degraded_seconds = raw
            .circuit_max_degraded_seconds
            .unwrap_or(DEFAULT_CIRCUIT_MAX_DEGRADED_SECONDS);
        if circuit_max_degraded_seconds == 0 {
            errors.push("circuit_max_degraded_seconds must be > 0".to_string());
        }

        // Present-but-malformed model ids fail load
        // through the same accumulated-error surface as every other
        // field. Unset/blank (normalised to `None` by
        // `from_raw_env`) stays legal at load — presence is
        // engine-entry's call (`require_model` rider).
        let llm = LlmConfig::from_raw_env(&ctx.env);
        for (field, value) in [
            ("llm.model", llm.model.as_deref()),
            ("llm.verifier_model", llm.verifier_model.as_deref()),
        ] {
            if let Some(value) = value {
                if let Err(message) = validate_model_shape(field, value) {
                    errors.push(message);
                }
            }
        }

        // USD pricing startup fetch (automatic rates sourcing):
        // a stage model that still does not resolve (no
        // override, no cache card) would fail closed in the
        // coverage validation below before any tick refresh
        // could run — a model swap with no hand-written rates
        // would dead-end the daemon at startup. Fetch the
        // catalog once here (sync, on a scoped thread — load
        // runs pre-runtime on daemon paths) and merge before
        // validation. Only on this would-fail leg: a resolving
        // load never touches the network. Lookup off skips the
        // fetch entirely — the coverage check below then refuses
        // naming the missing override instead.
        let mut startup_fetch_failure: Option<String> = None;
        if let Some(ar) = review.as_mut() {
            if ar.usd_pricing_lookup
                && ar.usd_ceiling_micro.is_some()
                && usd_stage_models(&llm)
                    .iter()
                    .any(|(_, model)| model.is_some_and(|m| !ar.usd_rates.contains_key(m)))
                && !crate::llm::pricing::refresh_throttled()
            {
                // Shared ≤30s startup budget across both
                // fetches: gateway first (route-exact),
                // registry second only if a stage model still
                // does not resolve and budget remains.
                let leg_started = std::time::Instant::now();
                let budget = std::time::Duration::from_secs(30);
                if let Some(base_url) = llm
                    .base_url
                    .as_deref()
                    .map(str::trim)
                    .filter(|v| !v.is_empty())
                {
                    let now_unix = chrono::Utc::now().timestamp();
                    let remaining = budget.saturating_sub(leg_started.elapsed());
                    match crate::llm::pricing::fetch_gateway_catalog_sync_with_timeout(
                        base_url,
                        llm.api_key.as_deref(),
                        remaining,
                    ) {
                        Ok(catalog) => {
                            if !catalog.context_windows.is_empty() {
                                let ctx_cache = crate::llm::pricing::CachedContextWindows::new(
                                    now_unix,
                                    catalog.context_windows,
                                );
                                if let Err(err) = crate::llm::pricing::store_context_window_cache(
                                    &state_dir, &ctx_cache,
                                ) {
                                    tracing::warn!(
                                        event = "context_window_cache_store_failed",
                                        error = %err,
                                        "fetched context windows could not be persisted; resolving from them for this load only"
                                    );
                                }
                                crate::llm::pricing::apply_context_window_cache(ar, &ctx_cache);
                            }
                            if !catalog.pricing.is_empty() {
                                let cache = crate::llm::pricing::CachedPricing::new(
                                    now_unix,
                                    catalog.pricing,
                                );
                                if let Err(err) =
                                    crate::llm::pricing::store_pricing_cache(&state_dir, &cache)
                                {
                                    tracing::warn!(
                                        event = "usd_pricing_cache_store_failed",
                                        error = %err,
                                        "fetched pricing cards could not be persisted; resolving from them for this load only"
                                    );
                                }
                                crate::llm::pricing::apply_pricing_cache(ar, &cache);
                            } else {
                                tracing::warn!(
                                    event = "usd_pricing_fetch_empty",
                                    "gateway catalog priced no models; keeping previous pricing cache"
                                );
                                startup_fetch_failure =
                                    Some("gateway catalog priced no models".to_string());
                                crate::llm::pricing::note_failed_attempt();
                            }
                        }
                        Err(err) => {
                            tracing::warn!(
                                event = "usd_pricing_fetch_failed",
                                error = %err,
                                "gateway pricing fetch failed; stale pricing cache (if any) still binds"
                            );
                            startup_fetch_failure = Some(err.to_string());
                            crate::llm::pricing::note_failed_attempt();
                        }
                    }
                }
                if usd_stage_models(&llm)
                    .iter()
                    .any(|(_, model)| model.is_some_and(|m| !ar.usd_rates.contains_key(m)))
                {
                    let remaining = budget.saturating_sub(leg_started.elapsed());
                    if !remaining.is_zero() && !crate::llm::registry::registry_refresh_throttled() {
                        let now_unix = chrono::Utc::now().timestamp();
                        match crate::llm::registry::fetch_registry_index_sync(
                            &crate::llm::registry::registry_url(),
                            remaining,
                        ) {
                            Ok(index) if !index.is_empty() => {
                                let cache = crate::llm::registry::RegistryCacheFile::new(
                                    now_unix,
                                    index.entries().to_vec(),
                                );
                                if let Err(err) =
                                    crate::llm::registry::store_registry_cache(&state_dir, &cache)
                                {
                                    tracing::warn!(
                                        event = "usd_registry_cache_store_failed",
                                        error = %err,
                                        "fetched registry cards could not be persisted; resolving from them for this load only"
                                    );
                                }
                                let wanted: Vec<String> = usd_stage_models(&llm)
                                    .into_iter()
                                    .filter_map(|(_, model)| model.map(str::to_string))
                                    .collect();
                                let ambiguous = crate::llm::registry::apply_registry_index(
                                    ar,
                                    &cache.index(),
                                    cache.fetched_at_unix,
                                    &wanted,
                                );
                                if !ambiguous.is_empty() {
                                    tracing::warn!(
                                        event = "usd_registry_ambiguous",
                                        models = %ambiguous.join(", "),
                                        "stage models match multiple registry entries at \
                                         different prices; treated as unresolved"
                                    );
                                }
                            }
                            Ok(_) => {
                                tracing::warn!(
                                    event = "usd_registry_fetch_empty",
                                    "registry catalog priced no models; keeping previous registry cache"
                                );
                                crate::llm::registry::note_registry_failed_attempt();
                            }
                            Err(err) => {
                                tracing::warn!(
                                    event = "usd_registry_fetch_failed",
                                    error = %err,
                                    "registry pricing fetch failed; registry cache (if any) still applies"
                                );
                                crate::llm::registry::note_registry_failed_attempt();
                            }
                        }
                    }
                }
            }
        }

        // USD stage-model coverage: while a ceiling is
        // set, every configured stage model needs a standard-rate
        // entry — silent free-riding on unknown rates is the
        // silent-failure class load validation exists to remove.
        if let Some(ar) = &review {
            // Ungated on map emptiness: an absent or explicitly
            // empty rates map reports here as missing entries for
            // both stage models (the required-rates error in
            // `resolve_usd_rates` names the map itself).
            if ar.usd_ceiling_micro.is_some() {
                // `ar.usd_rates` here is the MERGED map (config
                // overrides over gateway + registry cards):
                // presence means the model resolves from some
                // source.
                for (label, model) in usd_stage_models(&llm) {
                    match model {
                        None => errors.push(format!(
                            "review.usd_ceiling requires {label} to be set \
                             (rate coverage cannot be established)"
                        )),
                        Some(model) if !ar.usd_rates.contains_key(model) => {
                            let lookup_context = if ar.usd_pricing_lookup {
                                String::new()
                            } else {
                                "; usd_pricing_lookup is off, so no automatic \
                                 pricing lookup ran"
                                    .to_string()
                            };
                            let fetch_context = match &startup_fetch_failure {
                                Some(reason) => {
                                    format!("; startup pricing fetch failed: {reason}")
                                }
                                None => String::new(),
                            };
                            errors.push(format!(
                                "review.usd_rates has no entry for {label} \
                                 '{model}': no USD rate resolves from the config \
                                 override, the gateway pricing cache, or the \
                                 models.dev registry \
                                 (required while usd_ceiling is set); add a \
                                 review.usd_rates override entry for \
                                 '{model}', unset usd_ceiling, or restore \
                                 gateway pricing fetch{lookup_context}{fetch_context}"
                            ));
                        }
                        _ => {}
                    }
                }
            }
        }

        let scheduler_lease_ttl_seconds = raw
            .scheduler_lease_ttl_seconds
            .unwrap_or(DEFAULT_SCHEDULER_LEASE_TTL_SECONDS);
        if scheduler_lease_ttl_seconds == 0 {
            errors.push("scheduler_lease_ttl_seconds must be > 0".to_string());
        }
        let worker_lease_ttl_seconds = raw
            .worker_lease_ttl_seconds
            .unwrap_or(DEFAULT_WORKER_LEASE_TTL_SECONDS);
        if worker_lease_ttl_seconds == 0 {
            errors.push("worker_lease_ttl_seconds must be > 0".to_string());
        }
        let scheduler_transaction_budget_ms = raw
            .scheduler_transaction_budget_ms
            .unwrap_or(DEFAULT_SCHEDULER_TRANSACTION_BUDGET_MS);
        if scheduler_transaction_budget_ms == 0 {
            errors.push("scheduler_transaction_budget_ms must be > 0".to_string());
        }
        let drain_timeout_seconds = raw
            .drain_timeout_seconds
            .unwrap_or(DEFAULT_DRAIN_TIMEOUT_SECONDS);
        if drain_timeout_seconds == 0 {
            errors.push("drain_timeout_seconds must be > 0".to_string());
        }
        let backpressure_budget_ms = raw
            .backpressure_budget_ms
            .unwrap_or(DEFAULT_BACKPRESSURE_BUDGET_MS);
        if backpressure_budget_ms == 0 {
            errors.push("backpressure_budget_ms must be > 0".to_string());
        }

        if !errors.is_empty() {
            return Err(CaduceusError::Config(errors.join("; ")));
        }

        // Fail-open loud warn: with no ceiling the governor is
        // off, but an unpriced stage model must say so at load
        // (the footer will omit USD) rather than failing silent
        // at first render. Ceiling-set + unresolved refused
        // above, naming the model.
        if let Some(ar) = &review {
            if ar.usd_ceiling_micro.is_none() {
                let unresolved: Vec<String> = usd_stage_models(&llm)
                    .into_iter()
                    .filter_map(|(label, model)| {
                        let model = model?;
                        (!ar.usd_rates.contains_key(model)).then(|| format!("{label} '{model}'"))
                    })
                    .collect();
                if !unresolved.is_empty() {
                    let lookup_context = if ar.usd_pricing_lookup {
                        ""
                    } else {
                        "; usd_pricing_lookup is off, so automatic pricing \
                         lookup did not run"
                    };
                    tracing::warn!(
                        event = "usd_rates_unresolved",
                        models = %unresolved.join(", "),
                        "stage models have no resolvable USD rate (review.usd_rates \
                         override, gateway pricing cache, or models.dev registry); \
                         usd_ceiling is unset so the \
                         USD governor stays off and footers omit USD{lookup_context}"
                    );
                }
            }
        }

        Ok(Config {
            poll_interval_seconds,
            state_dir,
            state_backend,
            log_path,
            log_max_bytes,
            log_keep_files,
            workdir_base,
            watched_repos,
            run_timeout_seconds,
            http_timeout_seconds,
            git_timeout_seconds,
            transcript_max_bytes,
            run_retention_days,
            review_history_retention_days,
            run_artifact_bytes_ceiling,
            capture_bytes_ceiling,
            oci_run_bytes_ceiling,
            attic_bytes_ceiling,
            stale_run_hours,
            worktree_gc_older_than_days,
            worktree_gc_disabled,
            max_attempts_per_review,
            retry_backoff_seconds,
            feedback_author_allowlist,
            comment_forbidden_strings,
            github_app,
            github_token_from_gh_rung: false,
            github_token: None,
            api_base,
            dry_run,
            worker_parallelism,
            per_repo_parallelism,
            max_reviews_per_tick,
            discovery_max_pages,
            scheduler_lease_ttl_seconds,
            worker_lease_ttl_seconds,
            scheduler_transaction_budget_ms,
            drain_timeout_seconds,
            backpressure_budget_ms,

            circuit_failure_threshold,
            circuit_backoff_seconds,
            circuit_open_interval_seconds,
            circuit_max_degraded_seconds,
            repo_storage_root,
            sandbox,
            review,
            llm,
        })
    }

    /// Panics for hand-built Configs that bypass from_raw in OCI
    /// paths. Loaded configs may still have `sandbox == None`
    /// when the review engine is `in_process` — such callers
    /// must guard on `cfg.sandbox.is_some()`
    /// (tick reconcile does) or take the `assert_live` dispatch
    /// path, which fails cleanly.
    pub fn sandbox(&self) -> &SandboxConfig {
        self.sandbox
            .as_ref()
            .expect("sandbox section is required for the OCI executor")
    }

    /// Auto Review configuration. `None` = block absent = disabled.
    /// (The PR discovery step consumes this.)
    pub fn review(&self) -> Option<&ReviewConfig> {
        self.review.as_ref()
    }

    /// Mutable auto-review view (the pricing refresh applies
    /// freshly fetched rate cards through it).
    pub fn review_mut(&mut self) -> Option<&mut ReviewConfig> {
        self.review.as_mut()
    }

    /// Deterministic root-anchored defaults for tests. Avoids any
    /// host-dependent `Config::defaults()` constructor that would make
    /// tests flake.
    pub fn test_defaults(root: &Path) -> Self {
        let state_dir = root.join("state");
        let log_path = state_dir.join("processor.log");
        let workdir_base = root.join("workdirs");
        Self {
            poll_interval_seconds: DEFAULT_POLL_INTERVAL_SECONDS,
            state_dir,
            state_backend: "json".to_string(),
            log_path,
            log_max_bytes: DEFAULT_LOG_MAX_BYTES,
            log_keep_files: DEFAULT_LOG_KEEP_FILES,
            workdir_base,
            watched_repos: Vec::new(),
            run_timeout_seconds: DEFAULT_RUN_TIMEOUT_SECONDS,
            http_timeout_seconds: DEFAULT_HTTP_TIMEOUT_SECONDS,
            git_timeout_seconds: DEFAULT_GIT_TIMEOUT_SECONDS,
            transcript_max_bytes: DEFAULT_TRANSCRIPT_MAX_BYTES,
            run_retention_days: DEFAULT_RUN_RETENTION_DAYS,
            review_history_retention_days: DEFAULT_REVIEW_HISTORY_RETENTION_DAYS,
            run_artifact_bytes_ceiling: DEFAULT_RUN_ARTIFACT_BYTES_CEILING,
            capture_bytes_ceiling: DEFAULT_CAPTURE_BYTES_CEILING,
            oci_run_bytes_ceiling: DEFAULT_OCI_RUN_BYTES_CEILING,
            attic_bytes_ceiling: DEFAULT_ATTIC_BYTES_CEILING,
            stale_run_hours: DEFAULT_STALE_RUN_HOURS,
            worktree_gc_older_than_days: DEFAULT_WORKTREE_GC_OLDER_THAN_DAYS,
            worktree_gc_disabled: DEFAULT_WORKTREE_GC_DISABLED,
            max_attempts_per_review: DEFAULT_MAX_ATTEMPTS_PER_REVIEW,
            retry_backoff_seconds: DEFAULT_RETRY_BACKOFF_SECONDS,
            feedback_author_allowlist: Vec::new(),
            comment_forbidden_strings: Vec::new(),
            github_token: None,
            github_token_from_gh_rung: false,
            github_app: None,
            api_base: DEFAULT_API_BASE.to_string(),
            dry_run: false,
            worker_parallelism: DEFAULT_WORKER_PARALLELISM,
            per_repo_parallelism: DEFAULT_PER_REPO_PARALLELISM,
            max_reviews_per_tick: DEFAULT_WORKER_PARALLELISM
                .saturating_mul(DEFAULT_MAX_REVIEWS_PER_TICK_MULTIPLIER),
            discovery_max_pages: DEFAULT_DISCOVERY_MAX_PAGES,
            scheduler_lease_ttl_seconds: DEFAULT_SCHEDULER_LEASE_TTL_SECONDS,
            worker_lease_ttl_seconds: DEFAULT_WORKER_LEASE_TTL_SECONDS,
            scheduler_transaction_budget_ms: DEFAULT_SCHEDULER_TRANSACTION_BUDGET_MS,
            drain_timeout_seconds: DEFAULT_DRAIN_TIMEOUT_SECONDS,
            backpressure_budget_ms: DEFAULT_BACKPRESSURE_BUDGET_MS,
            circuit_failure_threshold: DEFAULT_CIRCUIT_FAILURE_THRESHOLD,
            circuit_backoff_seconds: DEFAULT_CIRCUIT_BACKOFF_SECONDS.to_vec(),
            circuit_open_interval_seconds: DEFAULT_CIRCUIT_OPEN_INTERVAL_SECONDS,
            circuit_max_degraded_seconds: DEFAULT_CIRCUIT_MAX_DEGRADED_SECONDS,
            repo_storage_root: root.join("repos"),
            // One valid default sandbox. `test_defaults` bypasses
            // from_raw, so the regex never sees the placeholder image;
            // YAML-loading tests supply real-shaped digests.
            sandbox: Some(SandboxConfig {
                engine: SandboxEngine::Docker,
                // Format-valid placeholder; `test_defaults` bypasses
                // from_raw, so the regex never sees it. YAML-loading
                // tests supply real-shaped digests.
                image: format!("placeholder/worker@sha256:{}", "0".repeat(64)),
                pull_policy: OciPullPolicy::IfMissing,
                resources: SandboxResources {
                    cpus: 2.0,
                    memory_mb: 2048,
                    pids: 256,
                    tmpfs_mb: 256,
                    shm_mb: 64,
                },
                network: SandboxNetwork::None,
                pass_env: Vec::new(),
                model: None,
                base_url: None,
                verifier_model: None,
                stop_timeout_seconds: DEFAULT_SANDBOX_STOP_TIMEOUT_SECONDS,
                kill_timeout_seconds: DEFAULT_SANDBOX_KILL_TIMEOUT_SECONDS,
                reconcile_timeout_seconds: DEFAULT_SANDBOX_RECONCILE_TIMEOUT_SECONDS,
                reserved_host_disk_mb: DEFAULT_SANDBOX_RESERVED_HOST_DISK_MB,
            }),
            // Auto Review disabled by default in tests; tests that
            // exercise the block set it explicitly.
            review: None,
            llm: LlmConfig::default(),
        }
    }

    /// Resolve configuration through the canonical chain.
    /// Captures the process environment and delegates to
    /// [`Config::load_with_context`] for the actual resolution.
    pub fn load() -> CaduceusResult<Self> {
        let env = RawEnv::from_process_env();
        Self::load_with_context(&env)
    }

    /// Load configuration from the OS environment via the canonical
    /// resolution chain without running GitHub token resolution.
    pub fn load_with_context_no_token(env: &RawEnv) -> CaduceusResult<Self> {
        let sources = sources_from_env(env)?;
        let raw = load_raw_from_candidates(&sources)?;
        let mut config = Config::from_raw(raw, &LoadContext { env: env.clone() })?;
        if let Some(ref value) = env.caduceus_dry_run {
            apply_dry_run_env(&mut config, value)?;
        }
        Ok(config)
    }

    /// Load configuration from the OS environment via the canonical
    /// resolution chain. Accepts a pre-captured [`RawEnv`] so tests can
    /// drive the loader deterministically without mutating process state.
    pub fn load_with_context(env: &RawEnv) -> CaduceusResult<Self> {
        let mut config = Self::load_with_context_no_token(env)?;
        // Resolve the GitHub token using the environment chain when
        // neither a token nor a `github_app` block is configured.
        resolve_if_missing(&mut config, &crate::infra::config::token::OsEnv)?;
        Ok(config)
    }

    /// Load configuration from a single, explicit file path.
    ///
    /// The file is a flat Caduceus config whose top-level keys
    /// map to [`RawConfig`] directly. Unknown keys (including a
    /// top-level `caduceus:` wrapper) fail closed at parse time.
    ///
    /// This entry point is mostly useful for tests and for the
    /// `caduceus migrate-state` flow that needs to read a known file.
    /// The cron tick uses [`Config::load`]. Token resolution is
    /// intentionally NOT invoked here — `load_from` is a test seam
    /// and the `gh auth token` runner must not shell out from CI.
    /// Tests that need to assert strict-error behaviour use the
    /// runner-aware variant [`Config::load_from_with_env`].
    pub fn load_from(path: &Path) -> CaduceusResult<Self> {
        let raw = load_raw_from(path)?;
        Config::from_raw(
            raw,
            &LoadContext {
                env: RawEnv::default(),
            },
        )
    }

    /// Load configuration from a single, explicit file path with a
    /// pre-captured environment snapshot.
    ///
    /// This is the CLI seam for `$CADUCEUS_CONFIG`: the caller
    /// captures [`RawEnv::from_process_env()`] once and passes it
    /// in, so env-only config (LLM fields, dry-run) resolves exactly
    /// as on the canonical [`Config::load`] path while the explicit
    /// file still wins as the config source.
    ///
    /// Token resolution is intentionally NOT invoked here — as with
    /// [`Config::load_from`], the `gh auth token` runner must not
    /// shell out from this constructor; the token resolves at client
    /// build via [`Config::resolve_github_token`] (env chain + `gh`
    /// fallback, unchanged).
    ///
    /// Path handling mirrors the canonical explicit branch
    /// (`load_raw_from_candidates`): leading-tilde expansion, a
    /// hard `is_file` error naming the missing file, and the
    /// parse-error wrap.
    pub fn load_from_captured(path: &Path, env: &RawEnv) -> CaduceusResult<Self> {
        let expanded = expand_leading_tilde(path.to_path_buf());
        if !expanded.is_file() {
            return Err(CaduceusError::Config(format!(
                "$CADUCEUS_CONFIG points at {} but the file is missing",
                expanded.display()
            )));
        }
        let raw = load_raw_from(&expanded).map_err(|err| match err {
            CaduceusError::Yaml(yaml_err) => CaduceusError::Config(format!(
                "failed to parse {}: {yaml_err}",
                expanded.display()
            )),
            other => other,
        })?;
        let mut config = Config::from_raw(raw, &LoadContext { env: env.clone() })?;
        if let Some(ref value) = env.caduceus_dry_run {
            apply_dry_run_env(&mut config, value)?;
        }
        Ok(config)
    }

    /// CLI load seam: capture the process environment once and resolve
    /// the config chain (`$CADUCEUS_CONFIG` authoritative, else
    /// `~/.config/caduceus/config.yaml`) without requiring a GitHub token.
    /// Commands that talk to GitHub resolve auth via `resolve_auth_plan`
    /// at client construction.
    pub fn load_for_cli() -> CaduceusResult<Self> {
        let env = RawEnv::from_process_env();
        Self::load_with_context_no_token(&env)
    }

    /// Test-only entry point. Loads a standalone config from *path*
    /// and gives the test control over the environment and the
    /// ``gh auth token`` runner so token resolution is deterministic.
    ///
    /// Warning: despite the name, the environment control
    /// here is the token-resolution [`TokenEnv`] only — the load
    /// context env (`RawEnv`) is still [`RawEnv::default()`], so
    /// env-only LLM config does NOT resolve through this entry
    /// point. Production callers must use
    /// [`Config::load_from_captured`] (or [`Config::load`]).
    pub fn load_from_with_env(
        path: &Path,
        env: &dyn TokenEnv,
        runner: &dyn GhRunner,
    ) -> CaduceusResult<Self> {
        let raw = load_raw_from(path)?;
        let mut config = Config::from_raw(
            raw,
            &LoadContext {
                env: RawEnv::default(),
            },
        )?;
        resolve_if_missing_with_runner(&mut config, env, runner)?;
        Ok(config)
    }

    /// Test-only entry point. The two ``Option<Path>`` slots pin the
    /// configuration source at each level of the documented chain
    /// independently so unit tests can drive every precedence case.
    ///
    /// * `env` — value of `$CADUCEUS_CONFIG`, when set.
    /// * `standalone` — path to the standalone config file (default
    ///   `~/.config/caduceus/config.yaml`); `None` skips that level.
    ///
    /// This entry point reads ``CADUCEUS_DRY_RUN`` from the process env
    /// directly for backwards compatibility with existing tests. New
    /// tests should use [`Config::load_with_context`] for full
    /// deterministic control.
    ///
    /// Warning: like [`Config::load_from`], the load context
    /// env here is [`RawEnv::default()`] — env-only LLM config
    /// resolves to `None` through this entry point, and the direct
    /// process-env `CADUCEUS_DRY_RUN` read is a backwards-compat
    /// anomaly, not a pattern to copy. Production callers must use
    /// [`Config::load_with_context`].
    #[doc(hidden)]
    pub fn load_with_paths(env: Option<&Path>, standalone: Option<&Path>) -> CaduceusResult<Self> {
        let sources = resolve_sources(env, standalone)?;
        let raw = load_raw_from_candidates(&sources)?;
        let mut config = Config::from_raw(
            raw,
            &LoadContext {
                env: RawEnv::default(),
            },
        )?;
        // Token resolution is intentionally NOT invoked here. This is
        // a test seam and the `gh auth token` runner must not shell
        // out from CI runners. Production cron tick uses [`Config::load`]
        // which routes through [`Config::load_with_context`] where the
        // chain runs.
        // ``CADUCEUS_DRY_RUN`` is read from the process env via the
        // same path the daemon uses at runtime. Tests that need to
        // pin the dry-run behaviour set the env var themselves and
        // call ``Config::apply_dry_run`` directly.
        if let Some(value) = std::env::var_os("CADUCEUS_DRY_RUN") {
            apply_dry_run_env(&mut config, &value.to_string_lossy())?;
        }
        Ok(config)
    }

    /// Override ``dry_run`` with a value that was read from the
    /// ``CADUCEUS_DRY_RUN`` environment variable. Returns an error
    /// for any value other than ``1``/``true``/``yes`` (true) or
    /// ``0``/``false``/``no`` (false).
    pub fn apply_dry_run_env(&mut self, value: &str) -> CaduceusResult<()> {
        apply_dry_run_env(self, value)
    }

    /// Resolve the GitHub authentication token for this configuration.
    ///
    /// Hierarchy:
    ///
    /// 1. A token already resolved onto the config (`github_token` field), when non-empty.
    /// 2. `$CADUCEUS_GITHUB_TOKEN` environment variable, when non-empty.
    /// 3. `$GITHUB_TOKEN` environment variable, when non-empty.
    /// 4. `gh auth token` subprocess output, when non-empty.
    ///
    /// Empty / whitespace-only values are skipped at every level.
    /// Errors at any level preserve the secret (only the failure
    /// reason and a hint are surfaced).
    pub fn resolve_github_token(&self, env: &dyn TokenEnv) -> CaduceusResult<ResolvedToken> {
        let resolved = resolve_token_chain(self, env, &RealGhRunner)?;
        // Log the resolution path (source name only, never
        // the value) at this single choke point so both client
        // builds surface which rung produced the token.
        tracing::info!(
            event = "github_token_resolved",
            source = resolved.source.as_str(),
            "github token resolved"
        );
        Ok(resolved)
    }

    /// Resolve the full GitHub auth plan for this configuration.
    ///
    /// A configured `github_app` block wins over the static token
    /// chain: the plan carries the validated app config plus the
    /// loaded PEM (registered as a secret value, never logged).
    /// Without a block, the plan is the static chain outcome.
    pub fn resolve_auth_plan(
        &self,
        env: &dyn token::TokenEnv,
    ) -> CaduceusResult<token::AuthResolution> {
        let plan = token::resolve_auth_plan(self, env, &token::RealGhRunner)?;
        let source = match &plan {
            token::AuthResolution::App { .. } => "github_app",
            token::AuthResolution::Static(resolved) => resolved.source.as_str(),
        };
        tracing::info!(
            event = "github_auth_resolved",
            source = source,
            "github auth resolved"
        );
        Ok(plan)
    }
}

/// Cancel reviews whose PR merged. `true` unless a `review`
/// block explicitly sets `cancel_if_merged: false`. An absent block
/// still returns `true` so finalize/publish under
/// [`Config::test_defaults`] (no block) take the cancel path.
pub fn cancel_on_merge(cfg: &Config) -> bool {
    cfg.review()
        .map(|ar| ar.cancel_if_merged)
        .unwrap_or(DEFAULT_CANCEL_IF_MERGED)
}

/// Whether review comments publish the Spend & tokens footer
/// (`review.show_spend`). Default `false` (also when the
/// block is absent): spend figures stay in logs/capture.
pub fn show_spend(cfg: &Config) -> bool {
    cfg.review().map(|ar| ar.show_spend).unwrap_or(false)
}

/// Whether automatic USD rates sourcing runs
/// (`review.usd_pricing_lookup`, resolved at load with the
/// ceiling as the absent-key default). Default `false` (also
/// when the block is absent): hand-written `usd_rates`
/// overrides stay the only pricing source.
pub fn usd_pricing_lookup(cfg: &Config) -> bool {
    cfg.review()
        .map(|ar| ar.usd_pricing_lookup)
        .unwrap_or(false)
}

/// Whether execution-only tool batching is enabled
/// (`review.tool_batching`). Default `true` when the review
/// block is present and the key is omitted. An absent block
/// (including [`Config::test_defaults`]) stays off so the
/// worker honors the host-stamped envelope via OR.
pub fn tool_batching(cfg: &Config) -> bool {
    cfg.review().map(|ar| ar.tool_batching).unwrap_or(false)
}

/// Whether the token-keyed (35%/65%) coverage inventory
/// nudges are enabled (`review.coverage_token_nudge`).
/// Defaults `true` when `review:` is present; absent block
/// resolves `false` so OCI `coverage_token_nudge: false`
/// rollback survives the worker OR.
pub fn coverage_token_nudge(cfg: &Config) -> bool {
    cfg.review()
        .map(|ar| ar.coverage_token_nudge)
        .unwrap_or(false)
}

/// Whether the saturation-aware clean-exit guard is
/// enabled (`review.saturation_clean_exit_guard`).
/// Default `false` (also when the block is absent).
pub fn saturation_clean_exit_guard(cfg: &Config) -> bool {
    cfg.review()
        .map(|ar| ar.saturation_clean_exit_guard)
        .unwrap_or(false)
}

/// Whether the advisory Check Runs lane is enabled
/// (`review.checks_enabled`). Default `true` — including an
/// absent block — the opposite polarity of [`show_spend`]: the
/// lane runs unless the operator opts out.
pub fn checks_enabled(cfg: &Config) -> bool {
    cfg.review().map(|ar| ar.checks_enabled).unwrap_or(true)
}

/// Resolved Check Run conclusion map (`review.check_conclusions`).
pub fn review_conclusion_map(cfg: &Config) -> ConclusionMap {
    cfg.review()
        .map(|ar| ar.check_conclusions.to_conclusion_map())
        .unwrap_or_default()
}

/// Per-review token ceiling across all stages. The
/// resolved `review.token_ceiling` when a block is present;
/// an absent block (e.g. `Config::test_defaults`) resolves the
/// recommended-preset default so engine launch checks always see
/// the same bound production runs with.
pub fn review_token_ceiling(cfg: &Config) -> u64 {
    cfg.review()
        .map(|ar| ar.token_ceiling)
        .unwrap_or(DEFAULT_TOKEN_CEILING)
}

/// Resolved `review.max_changed_files` when a block is present;
/// [`DEFAULT_MAX_CHANGED_FILES`] otherwise (mirrors
/// [`review_token_ceiling`]).
pub fn review_max_changed_files(cfg: &Config) -> usize {
    cfg.review()
        .map(|ar| ar.max_changed_files)
        .unwrap_or(DEFAULT_MAX_CHANGED_FILES)
}

/// Resolved `review.budget_preset` when a block is present;
/// `Recommended` otherwise (mirrors [`review_token_ceiling`]).
pub fn review_budget_preset(cfg: &Config) -> BudgetPreset {
    cfg.review().map(|ar| ar.budget_preset).unwrap_or_default()
}

/// Resolved expert limits when a block is present; all-`None`
/// otherwise (mirrors [`review_token_ceiling`]).
pub fn review_expert_limits(cfg: &Config) -> ExpertLimits {
    cfg.review().map(|ar| ar.limits).unwrap_or_default()
}

/// Resolved USD ceiling in integer micro-USD, or `None` when
/// unset (the USD governor is off; mirrors
/// [`review_token_ceiling`]'s absent-block posture).
pub fn review_usd_ceiling_micro(cfg: &Config) -> Option<u64> {
    cfg.review().and_then(|ar| ar.usd_ceiling_micro)
}

/// Resolved standard-rate cards keyed by configured model id,
/// or `None` when no `review` block is present.
pub fn review_usd_rates(cfg: &Config) -> Option<&std::collections::BTreeMap<String, UsdRates>> {
    cfg.review().map(|ar| &ar.usd_rates)
}

/// Resolved `review.gate_mode` when a block is present;
/// `SeverityVerdict` otherwise (mirrors [`review_token_ceiling`]).
pub fn review_gate_mode(cfg: &Config) -> GateMode {
    cfg.review().map(|ar| ar.gate_mode).unwrap_or_default()
}

pub fn review_context_window_tokens(cfg: &Config) -> Option<u64> {
    cfg.review().and_then(|ar| ar.context_window_tokens)
}

/// Resolve the effective finder prompt-token limit and its provenance.
/// Returns `(0, ContextWindowSource::Override)` when disabled via `0`.
pub fn resolve_finder_max_prompt_tokens(cfg: &Config, model: &str) -> (u64, ContextWindowSource) {
    use crate::review::engine::finder::{effective_prompt_limit, DEFAULT_MAX_PROMPT_TOKENS};
    if let Some(override_tokens) = review_context_window_tokens(cfg) {
        let limit = if override_tokens == 0 {
            0
        } else {
            effective_prompt_limit(override_tokens)
        };
        return (limit, ContextWindowSource::Override);
    }
    if let Some(ar) = cfg.review() {
        if let Some(&window) = ar.discovered_context_windows.get(model) {
            let source = ar
                .discovered_context_window_sources
                .get(model)
                .copied()
                .unwrap_or(ContextWindowSource::Default);
            return (effective_prompt_limit(window), source);
        }
    }
    (DEFAULT_MAX_PROMPT_TOKENS, ContextWindowSource::Default)
}

/// The resolver's absent-key `review` block: every field at the
/// value an omitted YAML key resolves to, so a transplanted block
/// leaves every unrelated accessor reading exactly as before.
fn absent_key_review_config() -> ReviewConfig {
    ReviewConfig {
        instruction: String::new(),
        draft_pull_requests: false,
        rerun_command: DEFAULT_RERUN_COMMAND.to_string(),
        fork_policy: None,
        publication_mode: PublicationMode::Update,
        engine: ReviewEngine::InProcess,
        gate_mode: GateMode::default(),
        min_display_confidence: Some(40),
        require_ci_pass: true,
        cancel_if_merged: DEFAULT_CANCEL_IF_MERGED,
        show_spend: false,
        // Intentionally false so OCI review.tool_batching: false rollback works under ||.
        tool_batching: false,
        // Intentionally false so OCI coverage_token_nudge: false rollback works under ||.
        coverage_token_nudge: false,
        saturation_clean_exit_guard: false,
        checks_enabled: true,
        check_conclusions: CheckConclusionsConfig::default(),
        merge_poll_interval_seconds: DEFAULT_MERGE_POLL_INTERVAL_SECONDS,
        token_ceiling: BudgetPreset::Recommended.default_token_ceiling(),
        max_changed_files: DEFAULT_MAX_CHANGED_FILES,
        budget_preset: BudgetPreset::Recommended,
        limits: ExpertLimits::default(),
        usd_ceiling_micro: None,
        usd_pricing_lookup: false,
        usd_rates: std::collections::BTreeMap::new(),
        usd_rate_sources: std::collections::BTreeMap::new(),
        context_window_tokens: None,
        discovered_context_windows: std::collections::BTreeMap::new(),
        discovered_context_window_sources: std::collections::BTreeMap::new(),
    }
}

impl Config {
    /// Transplant a host-resolved USD posture (ceiling, standard
    /// rates, and pricing lookup) onto this config. The OCI worker
    /// builds its engine config from [`Config::test_defaults`] (no
    /// `review` block), so without this its engine stamps zero USD
    /// meta and drops lookup-driven degraded notes.
    ///
    /// When no block is present one is created carrying the
    /// resolver's absent-key defaults — critically
    /// `token_ceiling` at the Recommended-preset default, the
    /// same value [`review_token_ceiling`] falls back to — so
    /// every non-USD accessor reads exactly as before. When a
    /// block is already present only the USD fields change.
    pub fn apply_usd_posture(
        &mut self,
        ceiling: Option<u64>,
        rates: std::collections::BTreeMap<String, UsdRates>,
        usd_pricing_lookup: bool,
    ) {
        let ar = self.review.get_or_insert_with(absent_key_review_config);
        ar.usd_ceiling_micro = ceiling;
        ar.usd_rates = rates;
        ar.usd_pricing_lookup = usd_pricing_lookup;
    }

    pub fn apply_token_ceiling(&mut self, token_ceiling: u64) {
        self.review
            .get_or_insert_with(absent_key_review_config)
            .token_ceiling = token_ceiling;
    }

    /// Transplant the host-resolved gate mode so the OCI worker
    /// engine gates under the same regime as the host (the parity
    /// seam for `review.gate_mode`). An absent block is created
    /// with the same absent-key defaults as [`Config::apply_usd_posture`].
    pub fn apply_gate_mode(&mut self, gate_mode: GateMode) {
        self.review
            .get_or_insert_with(absent_key_review_config)
            .gate_mode = gate_mode;
    }
}

/// The USD stage models whose rates the ceiling governs:
/// finder (`llm.model`) and verifier (resolved, falling back
/// to the finder model). Shared by load validation and
/// the doctor pricing-source row so both name the same set.
pub fn usd_stage_models(llm: &LlmConfig) -> [(&'static str, Option<&str>); 2] {
    [
        ("llm.model (finder)", llm.model.as_deref()),
        (
            "llm.verifier_model (verifier, resolved)",
            llm.verifier_model.as_deref().or(llm.model.as_deref()),
        ),
    ]
}

/// Parse one decimal $/Mtok rate string exactly into integer
/// nano-USD per million tokens. Accepts plain
/// non-negative decimals (`"0.30"`, `"1"`, `".5"`); rejects
/// signs, exponents, sub-nano precision (more than 9 fractional
/// digits) and overflow rather than rounding silently.
fn parse_usd_rate_nano(raw: &str) -> Option<u64> {
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    let (int_part, frac_part) = match raw.split_once('.') {
        Some((int_part, frac_part)) => (int_part, frac_part),
        None => (raw, ""),
    };
    if int_part.is_empty() && frac_part.is_empty() {
        return None;
    }
    if !int_part.bytes().all(|b| b.is_ascii_digit())
        || !frac_part.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    if frac_part.len() > 9 {
        return None;
    }
    let int_value: u64 = if int_part.is_empty() {
        0
    } else {
        int_part.parse().ok()?
    };
    let mut nano = int_value.checked_mul(1_000_000_000)?;
    if !frac_part.is_empty() {
        let frac_value: u64 = frac_part.parse().ok()?;
        let scale = 10u64.checked_pow((9 - frac_part.len()) as u32)?;
        nano = nano.checked_add(frac_value.checked_mul(scale)?)?;
    }
    Some(nano)
}

/// Resolve one raw rate field at `path`: malformed decimals are
/// always a load error; absence is an error only when
/// `required` (the caller applies the spend/ceiling rule for
/// `cache_read`).
fn usd_rate_required(
    path: &str,
    raw: Option<&String>,
    required: bool,
    errors: &mut Vec<String>,
) -> Option<u64> {
    match raw {
        Some(value) => match parse_usd_rate_nano(value) {
            Some(nano) => Some(nano),
            None => {
                errors.push(format!(
                    "{path}: '{value}' is not a non-negative decimal $/Mtok value"
                ));
                None
            }
        },
        None if required => {
            errors.push(format!("{path} is required"));
            None
        }
        None => None,
    }
}

fn parse_check_conclusion(
    field: &str,
    raw: Option<&str>,
    default: CheckConclusion,
    allow_cancelled: bool,
    errors: &mut Vec<String>,
) -> CheckConclusion {
    match raw {
        None => default,
        Some("success") => CheckConclusion::Success,
        Some("neutral") => CheckConclusion::Neutral,
        Some("failure") => CheckConclusion::Failure,
        Some("cancelled") if allow_cancelled => CheckConclusion::Cancelled,
        Some(other) => {
            let allowed = if allow_cancelled {
                "success, neutral, failure, or cancelled"
            } else {
                "success, neutral, or failure"
            };
            errors.push(format!(
                "review.check_conclusions.{field}: invalid value '{other}' (expected {allowed})"
            ));
            default
        }
    }
}

fn resolve_check_conclusions(
    raw: Option<RawCheckConclusionsConfig>,
    errors: &mut Vec<String>,
) -> CheckConclusionsConfig {
    let mut cfg = CheckConclusionsConfig::default();
    let Some(raw) = raw else {
        return cfg;
    };
    cfg.pass_suggestions = parse_check_conclusion(
        "pass_suggestions",
        raw.pass_suggestions.as_deref(),
        cfg.pass_suggestions,
        false,
        errors,
    );
    cfg.pass_warnings = parse_check_conclusion(
        "pass_warnings",
        raw.pass_warnings.as_deref(),
        cfg.pass_warnings,
        false,
        errors,
    );
    cfg.partial = parse_check_conclusion(
        "partial",
        raw.partial.as_deref(),
        cfg.partial,
        false,
        errors,
    );
    cfg.degraded = parse_check_conclusion(
        "degraded",
        raw.degraded.as_deref(),
        cfg.degraded,
        false,
        errors,
    );
    cfg.execution_error = parse_check_conclusion(
        "execution_error",
        raw.execution_error.as_deref(),
        cfg.execution_error,
        false,
        errors,
    );
    cfg.superseded_running = parse_check_conclusion(
        "superseded_running",
        raw.superseded_running.as_deref(),
        cfg.superseded_running,
        true,
        errors,
    );
    cfg
}

/// Resolve the raw `usd_rates` map into standard-rate cards.
/// `input`/`output` are always required per entry; `cache_read`
/// is required while a ceiling is set or spend is displayed
/// (cached input must never silently price at $0); `cache_write`
/// and `reasoning` stay optional with pricing-time defaults.
fn resolve_usd_rates(
    raw: Option<std::collections::BTreeMap<String, RawUsdRates>>,
    cache_read_required: bool,
    errors: &mut Vec<String>,
) -> std::collections::BTreeMap<String, UsdRates> {
    let mut resolved = std::collections::BTreeMap::new();
    let Some(raw_map) = raw else {
        // No override map at all: resolution falls through to
        // the gateway pricing cache merged after this resolver.
        // The stage-coverage check on the merged map is the
        // single fail-closed gate (it names the model).
        return resolved;
    };
    // An explicit empty map (`usd_rates: {}`) is likewise absent
    // for resolution purposes and falls through to the cache.
    for (model, entry) in raw_map {
        let base = format!("review.usd_rates.{model}");
        let input_nano =
            usd_rate_required(&format!("{base}.input"), entry.input.as_ref(), true, errors)
                .unwrap_or(0);
        let cache_read_nano = usd_rate_required(
            &format!("{base}.cache_read"),
            entry.cache_read.as_ref(),
            cache_read_required,
            errors,
        )
        .unwrap_or(0);
        let cache_write_nano = usd_rate_required(
            &format!("{base}.cache_write"),
            entry.cache_write.as_ref(),
            false,
            errors,
        );
        let output_nano = usd_rate_required(
            &format!("{base}.output"),
            entry.output.as_ref(),
            true,
            errors,
        )
        .unwrap_or(0);
        let reasoning_nano = usd_rate_required(
            &format!("{base}.reasoning"),
            entry.reasoning.as_ref(),
            false,
            errors,
        );
        let long_context = entry.long_context.map(|lc| {
            let lc_base = format!("{base}.long_context");
            let threshold_tokens = match lc.threshold_tokens {
                Some(v) if v > 0 => v,
                _ => {
                    errors.push(format!(
                        "{lc_base}.threshold_tokens is required and must be > 0"
                    ));
                    0
                }
            };
            UsdLongContextRates {
                threshold_tokens,
                input_nano: usd_rate_required(
                    &format!("{lc_base}.input"),
                    lc.input.as_ref(),
                    false,
                    errors,
                ),
                cache_read_nano: usd_rate_required(
                    &format!("{lc_base}.cache_read"),
                    lc.cache_read.as_ref(),
                    false,
                    errors,
                ),
                cache_write_nano: usd_rate_required(
                    &format!("{lc_base}.cache_write"),
                    lc.cache_write.as_ref(),
                    false,
                    errors,
                ),
                output_nano: usd_rate_required(
                    &format!("{lc_base}.output"),
                    lc.output.as_ref(),
                    false,
                    errors,
                ),
                reasoning_nano: usd_rate_required(
                    &format!("{lc_base}.reasoning"),
                    lc.reasoning.as_ref(),
                    false,
                    errors,
                ),
            }
        });
        resolved.insert(
            model,
            UsdRates {
                input_nano,
                cache_read_nano,
                cache_write_nano,
                output_nano,
                reasoning_nano,
                long_context,
                context_tiers: Vec::new(),
            },
        );
    }
    resolved
}

/// Resolve one expert `usize` limit: absent stays absent, zero or
/// above `max` is a load error.
fn expert_limit_usize(
    value: Option<u64>,
    field: &str,
    max: u64,
    errors: &mut Vec<String>,
) -> Option<usize> {
    let value = value?;
    if value == 0 {
        errors.push(format!("review.limits.{field} must be > 0"));
        return None;
    }
    if value > max {
        errors.push(format!(
            "review.limits.{field} must be <= {max}, got {value}"
        ));
        return None;
    }
    match usize::try_from(value) {
        Ok(v) => Some(v),
        Err(_) => {
            errors.push(format!("review.limits.{field} exceeds the supported range"));
            None
        }
    }
}

/// Resolve the expert token limit (already `u64`): absent stays
/// absent, zero or above `max` is a load error.
fn expert_limit_positive(value: Option<u64>, max: u64, errors: &mut Vec<String>) -> Option<u64> {
    let value = value?;
    if value == 0 {
        errors.push("review.limits.tokens must be > 0".to_string());
        return None;
    }
    if value > max {
        errors.push(format!(
            "review.limits.tokens must be <= {max}, got {value}"
        ));
        return None;
    }
    Some(value)
}

/// Resolve a raw `sandbox:` section into a validated [`SandboxConfig`].
///
/// Every default is applied here (the raw layer keeps every field
/// `Option`, consistent with the rest of the config). Each rejection
/// pushes an error naming its field into the shared `errors` vec; the
/// caller aggregates them into `CaduceusError::Config`.
fn resolve_sandbox(raw: RawSandboxConfig, env: &RawEnv, errors: &mut Vec<String>) -> SandboxConfig {
    let image = validate_digest_image_ref("sandbox.image", raw.image, errors);

    // engine — serde rejects unknown variants at YAML-parse time;
    // the default is applied here.
    let engine = raw.engine.unwrap_or_default();
    let pull_policy = raw.pull_policy.unwrap_or(OciPullPolicy::IfMissing);
    let network = raw.network.unwrap_or_default();
    let resources = resolve_sandbox_resources(raw.resources.unwrap_or_default(), errors);
    let pass_env = raw.pass_env.unwrap_or_default();
    // OCI pass_env deny validation: presence-independent
    // — a denied credential name, a reserved canonical/compat key, or
    // a malformed name fails config load regardless of whether the
    // variable exists in the daemon environment.
    validate_sandbox_pass_env(&pass_env, errors);

    // Declarative model fields: explicit-but-empty is a load
    // error, never silently undeclared; declared values are
    // stored trimmed (padding
    // never reaches the worker env) and otherwise verbatim.
    let declared_field =
        |value: Option<String>, field: &'static str, errors: &mut Vec<String>| -> Option<String> {
            let value = value?;
            let trimmed = value.trim().to_string();
            if trimmed.is_empty() {
                errors.push(format!("{field} must not be empty when declared"));
                None
            } else if let Err(message) = validate_model_shape(field, &trimmed) {
                // Same shape gate as the host `llm.model`: refusal
                // at load, never a mid-run env-file failure.
                errors.push(message);
                None
            } else {
                Some(trimmed)
            }
        };
    let model_declared = raw.model.is_some();
    let model = declared_field(raw.model, "sandbox.model", errors);
    let verifier_model = declared_field(raw.verifier_model, "sandbox.verifier_model", errors);
    // Dependency error only when `model` is absent: a declared-but-
    // invalid model already produced its own field error above.
    if verifier_model.is_some() && !model_declared {
        errors.push("sandbox.verifier_model requires sandbox.model to be declared".to_string());
    }
    let base_url = match raw.base_url {
        Some(raw_url) => {
            let trimmed = raw_url.trim().to_string();
            // The URL parser strips tabs/newlines, so guard the
            // stored-verbatim value's shape here: embedded
            // whitespace/control must refuse at load, not mid-run
            // at env-file creation.
            if trimmed.chars().any(|c| c.is_whitespace() || c.is_control()) {
                errors.push(
                    "sandbox.base_url must not contain whitespace or control characters"
                        .to_string(),
                );
                None
            } else {
                match crate::llm::client::validate_gateway_base_url(&trimmed) {
                    // Stored trimmed-verbatim (a trailing slash is
                    // kept): emission must not normalize.
                    Ok(_) => Some(trimmed),
                    Err(reason) => {
                        errors.push(format!("sandbox.base_url {reason}"));
                        None
                    }
                }
            }
        }
        None => None,
    };
    // Worker-key presence (host-key reuse): when the worker key
    // is in play via the same-name `pass_env` leg, at least one
    // source value must exist in the daemon environment — the
    // dedicated `CADUCEUS_WORKER_LLM_API_KEY` when set (it wins),
    // otherwise the host `CADUCEUS_LLM_API_KEY`, which the sandbox
    // resolver copies into the worker slot at resolve time.
    // Equal values load (one shared key); the residual risk
    // is disclosed in docs/auto-review.md. Neither
    // value is ever printed; empty counts as unset, matching the
    // resolver. Configs without the worker key in `pass_env`
    // are unaffected.
    if pass_env
        .iter()
        .any(|name| name == crate::executor::sandbox_spec::WORKER_LLM_API_KEY_ENV)
    {
        let worker_key = env
            .caduceus_worker_llm_api_key
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let host_key = env
            .caduceus_llm_api_key
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if worker_key.is_none() && host_key.is_none() {
            errors.push(
                "sandbox.pass_env CADUCEUS_WORKER_LLM_API_KEY requires \
                 CADUCEUS_WORKER_LLM_API_KEY or CADUCEUS_LLM_API_KEY to be \
                 set in the daemon environment"
                    .to_string(),
            );
        }
    }

    let stop_timeout_seconds = raw
        .stop_timeout_seconds
        .unwrap_or(DEFAULT_SANDBOX_STOP_TIMEOUT_SECONDS);
    if stop_timeout_seconds == 0 {
        errors.push("sandbox.stop_timeout_seconds must be > 0".to_string());
    }
    let kill_timeout_seconds = raw
        .kill_timeout_seconds
        .unwrap_or(DEFAULT_SANDBOX_KILL_TIMEOUT_SECONDS);
    if kill_timeout_seconds == 0 {
        errors.push("sandbox.kill_timeout_seconds must be > 0".to_string());
    }
    let reconcile_timeout_seconds = raw
        .reconcile_timeout_seconds
        .unwrap_or(DEFAULT_SANDBOX_RECONCILE_TIMEOUT_SECONDS);
    if reconcile_timeout_seconds == 0 {
        errors.push("sandbox.reconcile_timeout_seconds must be > 0".to_string());
    }
    // `0` is a valid value and DISABLES the disk-pressure watchdog
    // (no sampling, no enforcement); any positive value is the
    // free-space floor in MB.
    let reserved_host_disk_mb = raw
        .reserved_host_disk_mb
        .unwrap_or(DEFAULT_SANDBOX_RESERVED_HOST_DISK_MB);

    SandboxConfig {
        engine,
        image,
        pull_policy,
        resources,
        network,
        pass_env,
        model,
        base_url,
        verifier_model,
        stop_timeout_seconds,
        kill_timeout_seconds,
        reconcile_timeout_seconds,
        reserved_host_disk_mb,
    }
}

/// Resolve the raw `resources:` block. `cpus` rejects non-finite
/// values (YAML `.nan` parses to f64 NaN and would slip a `<`
/// comparison) before the floor check.
fn resolve_sandbox_resources(
    raw: RawSandboxResources,
    errors: &mut Vec<String>,
) -> SandboxResources {
    let cpus = raw.cpus.unwrap_or(2.0);
    if !cpus.is_finite() || !(0.25..=256.0).contains(&cpus) {
        errors.push(format!(
            "sandbox.resources.cpus must be >= 0.25 and <= 256, got {cpus}"
        ));
    }
    let memory_mb = raw.memory_mb.unwrap_or(2048);
    if !(64..=1_048_576).contains(&memory_mb) {
        errors.push(format!(
            "sandbox.resources.memory_mb must be >= 64 and <= 1048576, got {memory_mb}"
        ));
    }
    let pids = raw.pids.unwrap_or(256);
    if !(16..=1_048_576).contains(&pids) {
        errors.push(format!(
            "sandbox.resources.pids must be >= 16 and <= 1048576, got {pids}"
        ));
    }
    // tmpfs_mb / shm_mb floors: zero would let the engine apply its
    // DEFAULT tmpfs size (`--tmpfs /tmp:size=0m` — Docker treats a
    // zero size as unbounded), which would silently weaken the
    // bounded-tmpfs baseline. Negatives are impossible
    // (serde type error at parse time).
    let tmpfs_mb = raw.tmpfs_mb.unwrap_or(256);
    if !(1..=1_048_576).contains(&tmpfs_mb) {
        errors.push(format!(
            "sandbox.resources.tmpfs_mb must be >= 1 and <= 1048576, got {tmpfs_mb}"
        ));
    }
    let shm_mb = raw.shm_mb.unwrap_or(64);
    if !(1..=1_048_576).contains(&shm_mb) {
        errors.push(format!(
            "sandbox.resources.shm_mb must be >= 1 and <= 1048576, got {shm_mb}"
        ));
    }
    SandboxResources {
        cpus,
        memory_mb,
        pids,
        tmpfs_mb,
        shm_mb,
    }
}

/// Resolve a token when load did not already resolve one.
///
/// This is the production helper: it uses the real OS environment
/// and the real ``gh auth token`` runner. The public
/// [`Config::load_from_with_env`] entry point uses the runner-aware
/// variant so tests can inject a stub ``GhRunner``.
pub(crate) fn resolve_if_missing(cfg: &mut Config, env: &dyn TokenEnv) -> CaduceusResult<()> {
    resolve_if_missing_with_runner(cfg, env, &RealGhRunner)
}

fn resolve_if_missing_with_runner(
    cfg: &mut Config,
    env: &dyn TokenEnv,
    runner: &dyn GhRunner,
) -> CaduceusResult<()> {
    if cfg.github_token.is_some() || cfg.github_app.is_some() {
        // Already resolved or App-auth configured; do not consult the static PAT chain.
        return Ok(());
    }
    let resolved = resolve_token_chain(cfg, env, runner)?;
    cfg.github_token_from_gh_rung = resolved.source == TokenSource::GhCli;
    cfg.github_token = Some(resolved.token);
    tracing::info!(source = ?resolved.source, "GitHub token resolved");
    Ok(())
}

// Submodule declarations and re-exports. The public surface keeps
// `Config`, `RawConfig`, `OciPullPolicy`, etc. at `crate::infra::config::*`.

pub mod load;
pub mod setup;
pub mod token;

use self::load::*;
use self::setup::*;
use self::token::*;

// `load` exposes only `pub(crate)` items, so its names are brought in
// with a private glob; `setup` and `token` also export `pub` items and
// are re-exported to keep `crate::infra::config::*` reachable.
pub use setup::*;
pub use token::*;
