use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};

use crate::daemon::display::{self, DisplayStyle};
use crate::infra::error::{CaduceusError, CaduceusResult};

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
    // Neutralize state-derived text once, before dispatch, so
    // every human renderer inherits the pass (#884); the JSON
    // path keeps raw values.
    let (owned_report, owned_diagnostic) = neutralized(report, diagnostic);
    let report = &owned_report;
    let diagnostic = owned_diagnostic.as_ref();
    if !style.interactive {
        return render_human_plain(report, diagnostic);
    }
    render_human_interactive(report, diagnostic, style, width)
}

/// Neutralize terminal-hostile characters in state-derived
/// text (#884): queue/meta strings (`last_error`, diagnostics,
/// worker fields) reach the terminal verbatim from both human
/// renderers and can carry ANSI/OSC escape sequences. Each
/// C0/C1/DEL control char (`char::is_control`), Unicode
/// line/paragraph separator (U+2028/U+2029 — line-oriented
/// consumers split on these), and Cf format/bidi control
/// (zero-width, embedding/override/isolate, invisible-math,
/// Arabic letter mark, BOM) becomes `?` — visible, and the
/// value stays single-line with no visual reordering.
pub(super) fn neutralize_controls(value: &str) -> String {
    value
        .chars()
        .map(|c| if is_terminal_hostile(c) { '?' } else { c })
        .collect()
}

/// Characters that must not reach a terminal or line-oriented
/// output verbatim: Cc controls, Zl/Zp separators, and the Cf
/// format ranges (Unicode general category Cf as of the
/// pinned Unicode version, enumerated because std has no
/// general-category query).
fn is_terminal_hostile(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '\u{00AD}'
                | '\u{0600}'..='\u{0605}'
                | '\u{061C}'
                | '\u{06DD}'
                | '\u{070F}'
                | '\u{0890}'..='\u{0891}'
                | '\u{08E2}'
                | '\u{180E}'
                | '\u{200B}'..='\u{200F}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202A}'..='\u{202E}'
                | '\u{2060}'..='\u{2064}'
                | '\u{2066}'..='\u{206F}'
                | '\u{FEFF}'
                | '\u{FFF9}'..='\u{FFFB}'
        )
}

/// Neutralize a path-shaped field the way the renderers print
/// it (`Path::display()`), returning a sanitized `PathBuf`.
fn neutralize_path(path: &Path) -> PathBuf {
    PathBuf::from(neutralize_controls(&path.display().to_string()))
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
pub(super) fn neutralized(
    report: &StatusReport,
    diagnostic: Option<&StatusDiagnostic>,
) -> (StatusReport, Option<StatusDiagnostic>) {
    let mut report = report.clone();
    report.state_dir = neutralize_path(&report.state_dir);
    report.phases = neutralized_counts(report.phases);
    report.review_phases = neutralized_counts(report.review_phases);
    if let Some(next_head) = &report.next_head {
        report.next_head = Some(neutralize_controls(next_head));
    }
    report.recent_errors = report
        .recent_errors
        .iter()
        .map(|err| neutralize_controls(err))
        .collect();
    for entry in &mut report.blocked_issues {
        entry.issue_key = neutralize_controls(&entry.issue_key);
        entry.blocked_source = neutralize_controls(&entry.blocked_source);
        entry.blocked_recovery_hint = neutralize_controls(&entry.blocked_recovery_hint);
        entry.last_error = neutralize_controls(&entry.last_error);
    }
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
        StatusDiagnostic::CorruptQueue { path, message } => StatusDiagnostic::CorruptQueue {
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
/// correct process exit code per `RUN-005`.
///
/// `state_backend` and `worker_arg` are forwarded to
/// [`super::build::build_report_with_worker_arg`] so review phase
/// counts use the same backend as the daemon and the readiness
/// probe reads the configured worker script argument.
pub fn report(
    state_dir: &Path,
    state_backend: &str,
    worker_arg: Option<&str>,
    json: bool,
) -> CaduceusResult<(String, Option<StatusDiagnostic>)> {
    let (report, diagnostic) =
        super::build::build_report_with_worker_arg(state_dir, state_backend, worker_arg)?;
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
