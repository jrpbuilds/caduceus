use std::collections::BTreeMap;
use std::path::Path;

use chrono::{DateTime, Utc};

use crate::daemon::display::DisplayStyle;
use crate::infra::error::{CaduceusError, CaduceusResult};
use crate::ui::sanitize::{neutralize_controls, neutralize_path};
use crate::ui::{ColorChoice, LayoutMode, StreamCaps, TermCaps};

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
    render_human_with_caps(
        report,
        diagnostic,
        TermCaps::detect(ColorChoice::Auto).stdout,
        None,
    )
}

/// [`render_human`] with the display policy resolved by the caller.
pub fn render_human_styled(
    report: &StatusReport,
    diagnostic: Option<&StatusDiagnostic>,
    style: DisplayStyle,
    width: usize,
) -> String {
    let caps = if style.interactive {
        StreamCaps::rich(width)
    } else {
        StreamCaps::plain(width)
    };
    render_human_with_caps(report, diagnostic, caps, None)
}

/// Render status using full Rule & Rail [`StreamCaps`] and optional API base
/// for clickable OSC 8 PR links.
pub fn render_human_with_caps(
    report: &StatusReport,
    diagnostic: Option<&StatusDiagnostic>,
    caps: StreamCaps,
    api_base: Option<&str>,
) -> String {
    let (owned_report, owned_diagnostic) = neutralized(report, diagnostic);
    let report = &owned_report;
    let diagnostic = owned_diagnostic.as_ref();
    if caps.layout == LayoutMode::Plain {
        return render_human_plain(report, diagnostic);
    }
    render_human_interactive(report, diagnostic, caps, api_base)
}

fn neutralized_counts(counts: BTreeMap<String, u64>) -> BTreeMap<String, u64> {
    let mut out = BTreeMap::new();
    for (label, count) in counts {
        *out.entry(neutralize_controls(&label)).or_insert(0) += count;
    }
    out
}

/// Clone `report`/`diagnostic` with every state-derived string
/// passed through [`neutralize_controls`], for the human
/// renderers. The JSON renderer is deliberately not routed
/// through this: JSON string escaping already renders control
/// characters inert.
fn neutralized(
    report: &StatusReport,
    diagnostic: Option<&StatusDiagnostic>,
) -> (StatusReport, Option<StatusDiagnostic>) {
    let mut report = report.clone();
    report.state_dir = neutralize_path(&report.state_dir);
    report.review_phases = neutralized_counts(report.review_phases);
    report.recent_errors = report
        .recent_errors
        .iter()
        .map(|err| neutralize_controls(err))
        .collect();
    for worker in &mut report.live_workers {
        worker.run_id = neutralize_controls(&worker.run_id);
        worker.issue = neutralize_controls(&worker.issue);
        worker.transcript_path = neutralize_path(&worker.transcript_path);
        worker.freshness = neutralize_controls(&worker.freshness);
    }
    report.diagnostics = report
        .diagnostics
        .iter()
        .map(|note| neutralize_controls(note))
        .collect();
    if let Some(pool_state) = &report.pool_state {
        report.pool_state = Some(neutralize_controls(pool_state));
    }
    if let Some(doctor) = &mut report.doctor {
        doctor.verdict = neutralize_controls(&doctor.verdict);
        for class in &mut doctor.disk_classes {
            class.class = neutralize_controls(&class.class);
        }
    }
    let diagnostic = diagnostic.map(|d| match d.clone() {
        StatusDiagnostic::CorruptState { path, message } => StatusDiagnostic::CorruptState {
            path: neutralize_path(&path),
            message: neutralize_controls(&message),
        },
        other => other,
    });
    (report, diagnostic)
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
/// correct process exit code.
///
/// `state_backend` is forwarded to [`super::build::build_report`]
/// so review phase counts use the same backend as the daemon.
pub fn report(
    state_dir: &Path,
    state_backend: &str,
    json: bool,
) -> CaduceusResult<(String, Option<StatusDiagnostic>)> {
    report_with_caps(
        state_dir,
        state_backend,
        json,
        TermCaps::detect(ColorChoice::Auto).stdout,
        None,
    )
}

/// [`report`] with caller-resolved terminal capabilities and optional API base.
pub fn report_with_caps(
    state_dir: &Path,
    state_backend: &str,
    json: bool,
    caps: StreamCaps,
    api_base: Option<&str>,
) -> CaduceusResult<(String, Option<StatusDiagnostic>)> {
    let (report, diagnostic) = super::build::build_report(state_dir, state_backend)?;
    if json {
        let payload = serde_json::json!({
            "app_version": env!("CARGO_PKG_VERSION"),
            "version": report.version,
            "state_dir": report.state_dir,
            "diagnostic": match diagnostic.as_ref() {
                Some(StatusDiagnostic::NoState) => Some("no_state"),
                Some(StatusDiagnostic::CorruptState { .. }) => Some("corrupt_state"),
                None => None,
            },
            "report": report,
        });
        let output = serde_json::to_string_pretty(&payload)
            .map_err(|err| CaduceusError::Other(format!("serialise status report: {err}")))?;
        Ok((output, diagnostic))
    } else {
        Ok((
            render_human_with_caps(&report, diagnostic.as_ref(), caps, api_base),
            diagnostic,
        ))
    }
}
