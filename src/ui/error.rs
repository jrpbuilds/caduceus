//! Structured stderr error rendering with source chains and actionable hints.

use std::error::Error;

use crate::infra::error::{scrub, CaduceusError};

use super::caps::{LayoutMode, StreamCaps};
use super::sanitize::neutralize_controls;
use super::theme::Theme;

/// Render a top-level CLI error for `stderr`.
///
/// Plain mode keeps the exact `caduceus: {err}` line (with secrets scrubbed)
/// for scripts and tests. Rich mode emits `error:`, an optional `caused by:`
/// chain, and an actionable `hint:` without echoing credentials or secret
/// values. `NoPublish` intentionally hides its wrapped inner source.
pub fn render_error(err: &CaduceusError, caps: StreamCaps) -> String {
    let scrubbed_msg = scrub(&err.to_string());
    if caps.layout == LayoutMode::Plain {
        return format!("caduceus: {scrubbed_msg}");
    }
    let theme = Theme::for_stream(caps);
    let mut out = format!(
        "{} {}",
        theme.paint(theme.error, "error:"),
        neutralize_controls(&scrubbed_msg)
    );

    if !matches!(err, CaduceusError::NoPublish { .. }) {
        let mut source = err.source();
        while let Some(cause) = source {
            out.push_str(&format!(
                "\n  {} {}",
                theme.paint(theme.key, "caused by:"),
                neutralize_controls(&scrub(&cause.to_string()))
            ));
            source = cause.source();
        }
    }

    if let Some(hint) = hint_for(err) {
        out.push_str(&format!(
            "\n  {} {}",
            theme.paint(theme.hint, "hint:"),
            neutralize_controls(hint)
        ));
    }
    out
}

fn hint_for(err: &CaduceusError) -> Option<&'static str> {
    match err {
        CaduceusError::Config(_) | CaduceusError::ConfigMissingSection { .. } => {
            Some("run `caduceus doctor --config-check` to validate your config file")
        }
        CaduceusError::StoreVersionUnsupported { .. } => {
            Some("upgrade `caduceus` or inspect the state store version before retrying")
        }
        CaduceusError::OciReadinessUnavailable { .. } => {
            Some("run `caduceus doctor` to inspect failing checks and remediation steps")
        }
        CaduceusError::StateCorrupt { .. } => {
            Some("preserve the corrupt file for inspection; never delete it blindly")
        }
        CaduceusError::TokenResolution(_) => {
            Some("set CADUCEUS_GITHUB_TOKEN, GITHUB_TOKEN, or configure github_app auth")
        }
        CaduceusError::Queue { .. } => Some("inspect queue entries with `caduceus review list`"),
        CaduceusError::OciCliNotFound { .. } | CaduceusError::OciEngineUnavailable { .. } => {
            Some("install or start the configured OCI engine, then re-run `caduceus doctor`")
        }
        CaduceusError::OciDiskPressure { .. } => {
            Some("run `caduceus worktree-gc` or free space on the configured state volume")
        }
        CaduceusError::RateLimited { .. } => {
            Some("wait for the GitHub rate-limit window to reset and retry")
        }
        CaduceusError::LlmApi { status: 401, .. } => {
            Some("verify CADUCEUS_LLM_API_KEY and re-run `caduceus doctor --llm-probe`")
        }
        _ => None,
    }
}
