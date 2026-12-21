use std::path::Path;

use chrono::{DateTime, Utc};

use crate::daemon::display::{self, DisplayStyle};
use crate::infra::error::{CaduceusError, CaduceusResult};

use super::build::build_report;
use super::render_interactive::render_human_interactive;
use super::render_plain::render_human_plain;
use super::types::{StatusDiagnostic, StatusReport};

/// `true` when heartbeats are present and the tick timestamps
/// imply the current tick has not finished yet (started after
/// the last recorded finish, or finish is still unset).
pub(super) fn tick_in_flight(report: &StatusReport) -> bool {
    if report.live_workers.is_empty() {
        return false;
    }
    match (report.last_tick_started, report.last_tick_finished) {
        (Some(started), Some(finished)) => started > finished,
        (Some(_), None) => true,
        _ => false,
    }
}

/// Render the report in the human-readable format the
/// README documents. The output is line-oriented and
/// stable across daemon versions; integration tests
/// pin the exact bytes.
pub fn render_human(report: &StatusReport, diagnostic: Option<&StatusDiagnostic>) -> String {
    render_human_styled(
        report,
        diagnostic,
        display::detect_style(),
        display::terminal_width(),
    )
}

/// [`render_human`] with the display policy resolved by the caller.
///
/// Plain mode is the legacy renderer verbatim (see [`super::render_plain::render_human_plain`]);
/// interactive mode adds SGR colour, status glyphs, and width-aware wrapping
/// without changing a label, a key, or a value.
pub fn render_human_styled(
    report: &StatusReport,
    diagnostic: Option<&StatusDiagnostic>,
    style: DisplayStyle,
    width: usize,
) -> String {
    if !style.interactive {
        return render_human_plain(report, diagnostic);
    }
    render_human_interactive(report, diagnostic, style, width)
}

pub(super) fn now_seconds_ago(updated_at: &DateTime<Utc>) -> i64 {
    let elapsed = Utc::now().signed_duration_since(*updated_at);
    elapsed.num_seconds().max(0)
}

/// Render the report as JSON. The output carries a
/// `version` field so consumers can detect schema
/// changes. The reporter always succeeds when the
/// report was built; the caller is responsible for
/// surfacing a separate diagnostic.
pub fn render_json(report: &StatusReport) -> CaduceusResult<String> {
    serde_json::to_string_pretty(report)
        .map_err(|err| CaduceusError::Other(format!("serialise status report: {err}")))
}

/// Public entry point that powers `caduceus status`. The
/// reporter is read-only; it does not take the daemon
/// lock. The CLI host passes `--json` to switch output
/// format, and maps the returned diagnostic to the
/// correct process exit code per `RUN-005`.
///
/// `state_backend` is forwarded to [`super::build::build_report`] so
/// review phase counts use the same backend as the daemon.
pub fn report(
    state_dir: &Path,
    state_backend: &str,
    json: bool,
) -> CaduceusResult<(String, Option<StatusDiagnostic>)> {
    let (report, diagnostic) = build_report(state_dir, state_backend)?;
    if json {
        // The JSON output embeds the diagnostic as a
        // top-level string so consumers can detect the
        // "no state yet" / "corrupt" cases without
        // parsing the human format.
        let payload = serde_json::json!({
            "app_version": env!("CARGO_PKG_VERSION"),
            "version": report.version,
            "state_dir": report.state_dir,
            "diagnostic": match diagnostic.as_ref() {
                Some(StatusDiagnostic::NoState) => Some("no_state"),
                Some(StatusDiagnostic::CorruptState { .. }) => Some("corrupt_state"),
                Some(StatusDiagnostic::CorruptQueue { .. }) => Some("corrupt_queue"),
                None => None,
            },
            "report": report,
        });
        let output = serde_json::to_string_pretty(&payload)
            .map_err(|err| CaduceusError::Other(format!("serialise status report: {err}")))?;
        Ok((output, diagnostic))
    } else {
        Ok((render_human(&report, diagnostic.as_ref()), diagnostic))
    }
}
