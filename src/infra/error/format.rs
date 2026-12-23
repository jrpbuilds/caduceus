use std::fmt;

use super::redact::scrub;
use super::CaduceusError;

impl fmt::Debug for CaduceusError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Every string field goes through `scrub`: Debug must never leak a token.
        let rendered = match self {
            CaduceusError::Config(s) => format!("Config({})", scrub(s)),
            CaduceusError::ConfigMissingSection { path } => {
                format!("ConfigMissingSection {{ path: {} }}", scrub(path))
            }
            CaduceusError::Io(err) => format!("Io({})", scrub(&err.to_string())),
            CaduceusError::Json(err) => format!("Json({})", scrub(&err.to_string())),
            CaduceusError::Yaml(err) => format!("Yaml({})", scrub(&err.to_string())),
            CaduceusError::Http(err) => format!("Http({})", scrub(&err.to_string())),
            CaduceusError::Git { operation, stderr } => {
                format!(
                    "Git {{ operation: {:?}, stderr: {} }}",
                    operation,
                    scrub(stderr)
                )
            }
            CaduceusError::HeadShaUnavailable { sha } => {
                format!("HeadShaUnavailable {{ sha: {} }}", scrub(sha))
            }
            CaduceusError::ReviewGone { reason } => {
                format!("ReviewGone {{ reason: {} }}", scrub(reason))
            }
            CaduceusError::GitHubApi { status, message } => format!(
                "GitHubApi {{ status: {status}, message: {} }}",
                scrub(message)
            ),
            CaduceusError::RateLimited {
                reset_at,
                remaining,
                limit,
            } => format!(
                "RateLimited {{ reset_at: {reset_at}, remaining: {remaining}, limit: {limit:?} }}"
            ),
            CaduceusError::TokenResolution(s) => {
                format!("TokenResolution({})", scrub(s))
            }
            CaduceusError::Worker { context, stderr } => format!(
                "Worker {{ context: {:?}, stderr: {} }}",
                context,
                scrub(stderr)
            ),
            CaduceusError::Worktree { context, stderr } => format!(
                "Worktree {{ context: {:?}, stderr: {} }}",
                context,
                scrub(stderr)
            ),
            CaduceusError::Queue { context, stderr } => format!(
                "Queue {{ context: {:?}, stderr: {} }}",
                context,
                scrub(stderr)
            ),
            CaduceusError::Push { context, stderr } => format!(
                "Push {{ context: {:?}, stderr: {} }}",
                context,
                scrub(stderr)
            ),
            CaduceusError::PushCollision {
                branch,
                remote_oid,
                local_oid,
            } => format!(
                "PushCollision {{ branch: {:?}, remote_oid: {:?}, local_oid: {:?} }}",
                branch, remote_oid, local_oid
            ),
            CaduceusError::StateCorrupt { path, message } => format!(
                "StateCorrupt {{ path: {:?}, message: {} }}",
                path,
                scrub(message)
            ),
            CaduceusError::StoreVersionUnsupported {
                backend,
                path,
                found,
                supported,
                guidance,
            } => format!(
                "StoreVersionUnsupported {{ backend: {:?}, path: {:?}, found: {}, supported: {}, guidance: {} }}",
                backend,
                path,
                found,
                supported,
                scrub(guidance)
            ),
            CaduceusError::ReviewSchemaVersion { found, supported } => format!(
                "ReviewSchemaVersion {{ found: {}, supported: {} }}",
                found, supported
            ),
            CaduceusError::ReviewSourceMutation {
                worktree_path,
                detail,
            } => format!(
                "ReviewSourceMutation {{ worktree_path: {:?}, detail: {} }}",
                worktree_path,
                scrub(detail)
            ),
            CaduceusError::ReconciliationFailed { stage, details } => format!(
                "ReconciliationFailed {{ stage: {:?}, details: {} }}",
                stage,
                scrub(details)
            ),
            CaduceusError::ConflictingMarker {
                stage,
                expected,
                actual,
            } => format!(
                "ConflictingMarker {{ stage: {:?}, expected: {:?}, actual: {:?} }}",
                stage, expected, actual
            ),
            CaduceusError::LeadershipContended { context, stderr } => format!(
                "LeadershipContended {{ context: {:?}, stderr: {} }}",
                context,
                scrub(stderr)
            ),
            CaduceusError::LeaseStale { context, stderr } => format!(
                "LeaseStale {{ context: {:?}, stderr: {} }}",
                context,
                scrub(stderr)
            ),
            CaduceusError::FencingTokenRegression {
                issue_key,
                stale_token,
                current_token,
            } => format!(
                "FencingTokenRegression {{ issue_key: {:?}, stale_token: {}, current_token: {} }}",
                issue_key, stale_token, current_token
            ),
            CaduceusError::Cancelled => "Cancelled".to_string(),
            CaduceusError::NoPublish { capture, .. } => format!(
                "NoPublish {{ capture: {} }}",
                if capture.is_some() {
                    "present"
                } else {
                    "absent"
                }
            ),
            CaduceusError::PoolSaturated {
                current_depth,
                max_depth,
            } => format!(
                "PoolSaturated {{ current_depth: {}, max_depth: {} }}",
                current_depth, max_depth
            ),
            CaduceusError::RepositoryExclusionHeld { repo_key } => {
                format!("RepositoryExclusionHeld {{ repo_key: {:?} }}", repo_key)
            }
            CaduceusError::DrainTimeout { timed_out_run_ids } => format!(
                "DrainTimeout {{ timed_out_run_ids: {:?} }}",
                timed_out_run_ids
            ),
            CaduceusError::CircuitOpen {
                scope,
                scope_id,
                retry_after,
                probe_in_flight,
            } => format!(
                "CircuitOpen {{ scope: {:?}, scope_id: {:?}, retry_after: {}, probe_in_flight: {} }}",
                scope, scope_id, retry_after, probe_in_flight
            ),
            CaduceusError::MaxDegradedAgeExceeded {
                scope,
                scope_id,
                opened_at,
            } => format!(
                "MaxDegradedAgeExceeded {{ scope: {:?}, scope_id: {:?}, opened_at: {} }}",
                scope, scope_id, opened_at
            ),
            CaduceusError::SymlinkedStorageRoot { path } => {
                format!("SymlinkedStorageRoot {{ path: {:?} }}", path)
            }
            CaduceusError::WorktreeReuseAfterFailure {
                run_id,
                worktree_path,
                last_state,
            } => format!(
                "WorktreeReuseAfterFailure {{ run_id: {:?}, worktree_path: {:?}, last_state: {} }}",
                run_id,
                worktree_path,
                scrub(last_state)
            ),
            CaduceusError::ModeNotPreserved {
                path,
                expected,
                observed,
            } => format!(
                "ModeNotPreserved {{ path: {:?}, expected: {:o}, observed: {:o} }}",
                path, expected, observed
            ),
            CaduceusError::OciCliNotFound { cli } => {
  format!("OciCliNotFound {{ cli: {:?} }}", cli)
  }
  CaduceusError::OciEngineUnavailable { detail } => {
  format!("OciEngineUnavailable {{ detail: {} }}", scrub(detail))
  }
  CaduceusError::OciMismatchedCliVersion { detail } => {
  format!("OciMismatchedCliVersion {{ detail: {} }}", scrub(detail))
  }
  CaduceusError::OciPullFailed { image, stderr } => format!(
  "OciPullFailed {{ image: {:?}, stderr: {} }}",
  image,
  scrub(stderr)
  ),
  CaduceusError::OciCreateFailed { context, stderr } => {
  format!(
  "OciCreateFailed {{ context: {:?}, stderr: {} }}",
  context,
  scrub(stderr)
  )
  }
  CaduceusError::OciStartFailed { context, stderr } => {
  format!(
  "OciStartFailed {{ context: {:?}, stderr: {} }}",
  context,
  scrub(stderr)
  )
  }
  CaduceusError::OciWaitFailed { context, stderr } => {
  format!(
  "OciWaitFailed {{ context: {:?}, stderr: {} }}",
  context,
  scrub(stderr)
  )
  }
  CaduceusError::OciStopFailed { context, stderr } => {
  format!(
  "OciStopFailed {{ context: {:?}, stderr: {} }}",
  context,
  scrub(stderr)
  )
  }
  CaduceusError::OciRemoveFailed { context, stderr } => {
  format!(
  "OciRemoveFailed {{ context: {:?}, stderr: {} }}",
  context,
  scrub(stderr)
  )
  }
  CaduceusError::OciUndeclaredMount { path } => {
  format!("OciUndeclaredMount {{ path: {:?} }}", path)
  }
  CaduceusError::OciMountConflict { detail } => {
  format!("OciMountConflict {{ detail: {} }}", scrub(detail))
  }
  CaduceusError::OciIdentityUnsupported { engine, mode, reason } => {
  format!(
  "OciIdentityUnsupported {{ engine: {:?}, mode: {:?}, reason: {} }}",
  engine, mode, scrub(reason)
  )
  }
  CaduceusError::OciSecretLeakSuspected { path } => {
  format!("OciSecretLeakSuspected {{ path: {:?} }}", path)
  }
  CaduceusError::OciSecretLeakDetected { run_id } => {
  format!("OciSecretLeakDetected {{ run_id: {:?} }}", run_id)
  }
            CaduceusError::ReducedContainmentNotAcknowledged => {
                "ReducedContainmentNotAcknowledged".to_string()
            }
            CaduceusError::OciImageNotDigestPinned { reference } => {
                format!("OciImageNotDigestPinned {{ reference: {:?} }}", reference)
            }
            CaduceusError::OciImageDigestMismatch {
                reference,
                expected,
                found,
            } => format!(
                "OciImageDigestMismatch {{ reference: {:?}, expected: {:?}, found: {:?} }}",
                reference, expected, found
            ),
            CaduceusError::OciImageArchitectureMismatch {
                reference,
                expected,
                found,
            } => format!(
                "OciImageArchitectureMismatch {{ reference: {:?}, expected: {:?}, found: {:?} }}",
                reference, expected, found
            ),
            CaduceusError::OciImageMissing { reference } => {
                format!("OciImageMissing {{ reference: {:?} }}", reference)
            }
            CaduceusError::OciImageInspectFailed { reference, detail } => format!(
                "OciImageInspectFailed {{ reference: {:?}, detail: {} }}",
                reference,
                scrub(detail)
            ),
            CaduceusError::OciDiskPressure {
                path,
                device_id,
                free_bytes,
                reserved_bytes,
            } => format!(
                "OciDiskPressure {{ path: {}, device_id: {}, free_bytes: {}, reserved_bytes: {} }}",
                scrub(path),
                device_id,
                free_bytes,
                reserved_bytes
            ),
            CaduceusError::OciReadinessUnavailable { failed_checks } => {
                let failures = failed_checks
                    .iter()
                    .map(|failure| {
                        format!(
                            "{}: {}; remediation: {}",
                            failure.check,
                            scrub(&failure.detail),
                            scrub(&failure.remediation)
                        )
                    })
                    .collect::<Vec<_>>();
                format!("OciReadinessUnavailable {{ failed_checks: {failures:?} }}")
            }
            CaduceusError::LlmApi { status, message } => {
                format!("LlmApi {{ status: {status}, message: {} }}", scrub(message))
            }
            CaduceusError::ModelRefusal { reason } => {
                format!("ModelRefusal {{ reason: {} }}", scrub(reason))
            }
            CaduceusError::Other(s) => format!("Other({})", scrub(s)),
        };
        f.write_str(&rendered)
    }
}

impl CaduceusError {
    /// Wrap a non-token message in `Other`; prefer typed variants where one exists.
    pub fn other<S: Into<String>>(message: S) -> Self {
        CaduceusError::Other(message.into())
    }

    /// `Cancelled`/`RateLimited` → 0, `NoPublish` delegates to its source,
    /// everything else → 1. Full CLI code table: `src/cli/mod.rs`.
    pub fn exit_code(&self) -> std::process::ExitCode {
        use std::process::ExitCode;
        match self {
            CaduceusError::Cancelled => ExitCode::from(0),
            CaduceusError::RateLimited { .. } => ExitCode::from(0),
            CaduceusError::NoPublish { source, .. } => source.exit_code(),
            _ => ExitCode::from(1),
        }
    }

    /// Innermost error: recurses through `NoPublish` so extractions see
    /// the engine failure, not the publication refusal.
    pub fn source_error(&self) -> &Self {
        match self {
            CaduceusError::NoPublish { source, .. } => source.source_error(),
            other => other,
        }
    }
}

/// Voice-validator errors, separate from [`CaduceusError`] so the validator
/// fails before any API mutation with a precise reason.
#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
pub enum VoiceError {
    /// First match only, so the operator sees which term to allowlist.
    #[error("voice: forbidden term matched: {found:?}")]
    Forbidden { found: String },

    #[error("voice: text exceeds limit of {limit} bytes")]
    TooLong { limit: usize },
}

impl VoiceError {
    /// Text-content failures: suppress retry; the operator adjusts the source text.
    pub fn is_terminal(&self) -> bool {
        match self {
            VoiceError::Forbidden { .. } => true,
            VoiceError::TooLong { .. } => true,
        }
    }
}

impl From<std::path::StripPrefixError> for CaduceusError {
    fn from(_: std::path::StripPrefixError) -> Self {
        CaduceusError::Other("strip prefix failed".to_string())
    }
}

// Only conversions that lose no information about the cause land here.

impl From<std::num::ParseIntError> for CaduceusError {
    fn from(err: std::num::ParseIntError) -> Self {
        CaduceusError::Other(format!("parse int: {err}"))
    }
}

/// Single source for both backends and directions, so the wording cannot
/// drift from the tests that assert on it.
pub fn store_version_guidance(newer_file: bool) -> String {
    if newer_file {
        "this state was written by a NEWER caduceus: upgrade the daemon \
         (git pull && cargo install --path .) or move the state directory \
         aside and reinitialise; see \
         https://github.com/jrpbuilds/caduceus/blob/main/docs/recovery.md"
            .to_string()
    } else {
        "this state was written by an OLDER caduceus: upgrade the daemon \
         to this version or newer and restart; see \
         https://github.com/jrpbuilds/caduceus/blob/main/docs/recovery.md"
            .to_string()
    }
}
