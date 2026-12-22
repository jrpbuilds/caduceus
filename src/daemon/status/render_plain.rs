use super::render::{neutralized, now_seconds_ago, tick_in_flight};
use super::types::{StatusDiagnostic, StatusReport};

fn push_diagnostics_plain(out: &mut String, report: &StatusReport) {
    if report.diagnostics.is_empty() {
        return;
    }
    out.push_str("  diagnostics:\n");
    for note in &report.diagnostics {
        out.push_str(&format!("    - {note}\n"));
    }
}

/// The byte-pinned legacy renderer. Kept as its own function so the plain
/// output contract (the `caduceus-daemon-ops` greps plus
/// `tests/daemon/status_test.rs`'s exact-byte pins) is auditable at a glance.
pub(super) fn render_human_plain(
    report: &StatusReport,
    diagnostic: Option<&StatusDiagnostic>,
) -> String {
    // Neutralize state-derived control characters before any
    // formatting (#884); the JSON path keeps raw values.
    let (owned_report, owned_diagnostic) = neutralized(report, diagnostic);
    let report = &owned_report;
    let diagnostic = owned_diagnostic.as_ref();
    let mut out = String::new();
    out.push_str("caduceus status\n");
    out.push_str(&format!("  state dir: {}\n", report.state_dir.display()));
    if let Some(d) = diagnostic {
        match d {
            StatusDiagnostic::NoState => {
                out.push_str("  no state yet — run `caduceus run` to bootstrap\n");
            }
            StatusDiagnostic::CorruptState { path, message } => {
                out.push_str(&format!("  state_meta corrupt: {}\n", path.display()));
                out.push_str(&format!("    {message}\n"));
            }
            StatusDiagnostic::CorruptQueue { path, message } => {
                out.push_str(&format!("  state.json corrupt: {}\n", path.display()));
                out.push_str(&format!("    {message}\n"));
            }
        }
        return out;
    }
    if let Some(started) = report.last_tick_started {
        out.push_str(&format!("  last tick started: {}\n", started.to_rfc3339()));
    } else {
        out.push_str("  last tick started: -\n");
    }
    if let Some(finished) = report.last_tick_finished {
        out.push_str(&format!(
            "  last tick finished: {}\n",
            finished.to_rfc3339()
        ));
    } else {
        out.push_str("  last tick finished: -\n");
    }
    if let Some(o) = report.last_outcome {
        out.push_str(&format!("  last outcome: {:?}\n", o));
    } else {
        out.push_str("  last outcome: -\n");
    }
    if tick_in_flight(report) {
        out.push_str(&format!(
            "  tick status: in flight ({} workers) — finished/outcome are last completed tick\n",
            report.live_workers.len()
        ));
    }
    if let Some(s) = report.last_http_status {
        out.push_str(&format!("  last http status: {s}\n"));
    }
    if let Some(next) = report.next_allowed_poll_at {
        out.push_str(&format!("  next allowed poll: {}\n", next.to_rfc3339()));
    }
    if report.state_corrupt {
        out.push_str("  STATE META CORRUPT — refusing to tick until cleared\n");
    }
    if let Some(ref pool) = report.pool_state {
        out.push_str(&format!("  pool state: {pool}\n"));
    }
    if let Some(doctor) = &report.doctor {
        out.push_str(&format!(
            "  doctor: {} (informational, generated {})\n",
            doctor.verdict,
            doctor.generated_at.to_rfc3339()
        ));
        if !doctor.disk_classes.is_empty() {
            let parts: Vec<String> = doctor
                .disk_classes
                .iter()
                .map(|class| format!("{}={}", class.class, class.bytes))
                .collect();
            out.push_str(&format!("  disk classes (bytes): {}\n", parts.join(", ")));
        }
        if doctor.processor_log_degraded {
            out.push_str("  processor log: rotation DEGRADED\n");
        }
    }
    out.push_str("  phases:\n");
    for (label, count) in &report.phases {
        out.push_str(&format!("    {label}: {count}\n"));
    }
    out.push_str("  review phases:\n");
    for (label, count) in &report.review_phases {
        out.push_str(&format!("    {label}: {count}\n"));
    }
    push_diagnostics_plain(&mut out, report);
    if let Some(head) = &report.next_head {
        out.push_str(&format!("  next head: {head}\n"));
    } else if let Some(earliest) = report.next_head_earliest_eligibility {
        out.push_str(&format!(
            "  next head: (all backed off) earliest eligibility = {}\n",
            earliest.to_rfc3339()
        ));
    } else {
        out.push_str("  next head: -\n");
    }
    if report.live_workers.is_empty() {
        out.push_str("  live workers: (none)\n");
    } else {
        out.push_str(&format!("  live workers: {}\n", report.live_workers.len()));
        for w in &report.live_workers {
            out.push_str(&format!(
                "    - {} issue={} pid={} freshness={} age={}s transcript={}\n",
                w.run_id,
                w.issue,
                w.pid,
                w.freshness,
                now_seconds_ago(&w.updated_at),
                w.transcript_path.display()
            ));
        }
    }
    if !report.blocked_issues.is_empty() {
        out.push_str("  blocked issues:\n");
        for entry in &report.blocked_issues {
            out.push_str(&format!("    - {}\n", entry.issue_key));
            out.push_str(&format!("      source: {}\n", entry.blocked_source));
            // The reason line is informational; an entry
            // can legitimately lack `last_error` if the
            // daemon routed it via a context-only path,
            // so we fall back to `-` to keep the section
            // shape stable.
            let reason = if entry.last_error.is_empty() {
                "-".to_string()
            } else {
                entry.last_error.clone()
            };
            out.push_str(&format!("      reason: {reason}\n"));
            out.push_str(&format!(
                "      recovery: {}\n",
                entry.blocked_recovery_hint
            ));
        }
    }
    if !report.recent_errors.is_empty() {
        out.push_str("  recent errors:\n");
        for err in &report.recent_errors {
            out.push_str(&format!("    - {err}\n"));
        }
    }
    out
}
