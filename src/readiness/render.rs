use std::path::Path;

use crate::infra::error::CaduceusResult;

use super::types::{CheckStatus, DiagnosticStatus, ReadinessReport, ReadinessVerdict};

/// Persist a report for display only.  The executor never calls this helper.
pub fn write_informational_report(
    state_dir: &Path,
    report: &ReadinessReport,
) -> CaduceusResult<()> {
    std::fs::create_dir_all(state_dir)?;
    let path = state_dir.join("doctor.json");
    let bytes = serde_json::to_vec_pretty(report)?;
    let temporary = state_dir.join("doctor.json.tmp");
    std::fs::write(&temporary, bytes)?;
    std::fs::set_permissions(
        &temporary,
        std::os::unix::fs::PermissionsExt::from_mode(0o600),
    )?;
    std::fs::rename(temporary, path)?;
    Ok(())
}

/// Render the report for operators without conflating diagnostic output with
/// the mandatory verdict.
pub fn render_human(report: &ReadinessReport) -> String {
    let mut output = String::from("caduceus doctor\n");
    for check in &report.checks {
        let label = match check.status {
            CheckStatus::Pass => "PASS",
            CheckStatus::Fail => "FAIL",
        };
        output.push_str(&format!("  [{label}] {}: {}\n", check.id, check.detail));
        if let Some(remediation) = &check.remediation {
            output.push_str(&format!("         remediation: {remediation}\n"));
        }
    }
    output.push_str(&format!(
        "  readiness: {}\n",
        match report.verdict {
            ReadinessVerdict::Ready => "READY",
            ReadinessVerdict::Unavailable => "UNAVAILABLE",
        }
    ));
    if let Some(engine) = &report.resolved_engine {
        output.push_str(&format!("  engine: {engine} (derived)\n"));
    }
    if let Some(canary) = &report.diagnostic_canary {
        output.push_str(&format!(
            "  diagnostic canary: {}: {}\n",
            match canary.status {
                DiagnosticStatus::Pass => "PASS",
                DiagnosticStatus::Skip => "SKIP",
                DiagnosticStatus::Failure => "FAILURE",
            },
            canary.detail,
        ));
    }
    if let Some(store) = &report.sqlite_store {
        if store.present {
            output.push_str(&format!(
                "  sqlite store: state.db {} bytes, wal {} bytes, freelist {} of {} pages, \
                 auto_vacuum={}, quick_check={}\n",
                store.db_bytes,
                store.wal_bytes,
                store.freelist_pages,
                store.page_count,
                store.auto_vacuum_mode,
                if store.quick_check_ok { "ok" } else { "FAILED" },
            ));
        } else {
            output.push_str("  sqlite store: not present\n");
        }
    }
    if !report.disk_classes.is_empty() {
        let parts: Vec<String> = report
            .disk_classes
            .iter()
            .map(|class| format!("{}={}", class.class, class.bytes))
            .collect();
        output.push_str(&format!("  disk classes (bytes): {}\n", parts.join(", ")));
    }
    if let Some(log) = &report.processor_log {
        if log.degraded {
            output.push_str(
                "  processor log: rotation DEGRADED (log writes bounded/dropped; \
                 see processor.log)\n",
            );
        }
    }
    if let Some(freshness) = &report.tick_freshness {
        output.push_str(&format!("  tick freshness: {}\n", freshness.describe()));
    }
    if let Some(pricing) = &report.usd_pricing {
        for row in &pricing.models {
            match &row.model {
                Some(model) => output.push_str(&format!(
                    "  usd pricing {} '{model}': {}\n",
                    row.label, row.source
                )),
                None => output.push_str(&format!("  usd pricing {}: {}\n", row.label, row.source)),
            }
        }
    }
    if let Some(app) = &report.diagnostic_github_app {
        output.push_str(&format!(
            "  diagnostic github_app: {}: {}\n",
            match app.status {
                DiagnosticStatus::Pass => "PASS",
                DiagnosticStatus::Skip => "SKIP",
                DiagnosticStatus::Failure => "FAILURE",
            },
            app.detail,
        ));
    }
    output
}
