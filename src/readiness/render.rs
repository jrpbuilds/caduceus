use std::path::Path;

use crate::infra::error::CaduceusResult;
use crate::ui::format::format_bytes_iec;
use crate::ui::layout::{pill, rail_block, section_header, wrap_hanging_ansi, KvBlock};
use crate::ui::measure::visible_width;
use crate::ui::sanitize::neutralize_controls;
use crate::ui::{Glyphs, LayoutMode, StreamCaps, Theme};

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

/// Render the readiness report in deterministic plain format for library
/// callers and tests. CLI handlers call [`render_human_with_caps`] for
/// TTY-styled output.
pub fn render_human(report: &ReadinessReport) -> String {
    render_human_with_caps(report, StreamCaps::plain(crate::ui::caps::FALLBACK_WIDTH))
}

/// Render the readiness report using explicit [`StreamCaps`].
///
/// Plain mode keeps the exact legacy byte layout; Rich mode renders Rule & Rail
/// sections with IEC sizes, neutralized strings, and a verdict pill.
pub fn render_human_with_caps(report: &ReadinessReport, caps: StreamCaps) -> String {
    if caps.layout == LayoutMode::Plain {
        return render_human_plain(report);
    }
    render_human_rich(report, caps)
}

fn render_human_plain(report: &ReadinessReport) -> String {
    let mut output = String::from("caduceus doctor\n");
    for check in &report.checks {
        let label = match check.status {
            CheckStatus::Pass => "PASS",
            CheckStatus::Fail => "FAIL",
        };
        output.push_str(&format!(
            "  [{label}] {}: {}\n",
            check.id,
            neutralize_controls(&check.detail)
        ));
        if let Some(remediation) = &check.remediation {
            output.push_str(&format!(
                "         remediation: {}\n",
                neutralize_controls(remediation)
            ));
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
        output.push_str(&format!(
            "  engine: {} (derived)\n",
            neutralize_controls(engine)
        ));
    }
    if let Some(canary) = &report.diagnostic_canary {
        output.push_str(&format!(
            "  diagnostic canary: {}: {}\n",
            match canary.status {
                DiagnosticStatus::Pass => "PASS",
                DiagnosticStatus::Skip => "SKIP",
                DiagnosticStatus::Failure => "FAILURE",
            },
            neutralize_controls(&canary.detail),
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
                neutralize_controls(&store.auto_vacuum_mode),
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
            .map(|class| format!("{}={}", neutralize_controls(&class.class), class.bytes))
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
        output.push_str(&format!(
            "  tick freshness: {}\n",
            neutralize_controls(&freshness.describe())
        ));
    }
    if let Some(pricing) = &report.usd_pricing {
        for row in &pricing.models {
            match &row.model {
                Some(model) => output.push_str(&format!(
                    "  usd pricing {} '{}': {}\n",
                    neutralize_controls(&row.label),
                    neutralize_controls(model),
                    neutralize_controls(&row.source)
                )),
                None => output.push_str(&format!(
                    "  usd pricing {}: {}\n",
                    neutralize_controls(&row.label),
                    neutralize_controls(&row.source)
                )),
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
            neutralize_controls(&app.detail),
        ));
    }
    output
}

fn render_human_rich(report: &ReadinessReport, caps: StreamCaps) -> String {
    let theme = Theme::for_stream(caps);
    let glyphs = Glyphs::for_stream(caps);
    let subtitle = report
        .resolved_engine
        .as_deref()
        .map(|engine| format!("engine: {}", neutralize_controls(engine)));
    let mut out = section_header("caduceus doctor", subtitle.as_deref(), caps, &theme);

    out.push_str(&theme.paint(theme.title, "Checks"));
    out.push('\n');
    let max_id = report
        .checks
        .iter()
        .map(|check| check.id.as_str().len())
        .max()
        .unwrap_or(0);
    for check in &report.checks {
        let id = check.id.as_str();
        let pad = " ".repeat(max_id.saturating_sub(id.len()) + 2);
        let detail = neutralize_controls(&check.detail);
        match check.status {
            CheckStatus::Pass => {
                let line = format!(
                    "  {} {id}{pad}{}",
                    theme.paint(theme.ok, glyphs.ok),
                    theme.paint(theme.neutral, &detail)
                );
                let hang = 4 + max_id + 2;
                if visible_width(&line) <= caps.width {
                    out.push_str(&line);
                } else {
                    out.push_str(&wrap_hanging_ansi(&line, caps.width, hang));
                }
                out.push('\n');
            }
            CheckStatus::Fail => {
                let line = format!(
                    "  {} {}{pad}{detail}",
                    theme.paint(theme.error, glyphs.fail),
                    theme.paint(theme.error, id),
                );
                let hang = 4 + max_id + 2;
                if visible_width(&line) <= caps.width {
                    out.push_str(&line);
                } else {
                    out.push_str(&wrap_hanging_ansi(&line, caps.width, hang));
                }
                out.push('\n');
                if let Some(remediation) = &check.remediation {
                    let rem = format!(
                        "    {} {}",
                        theme.paint(theme.hint, glyphs.arrow),
                        neutralize_controls(remediation)
                    );
                    if visible_width(&rem) <= caps.width {
                        out.push_str(&rem);
                    } else {
                        out.push_str(&wrap_hanging_ansi(&rem, caps.width, 6));
                    }
                    out.push('\n');
                }
            }
        }
    }

    let mut diag = KvBlock::new(2);
    if let Some(engine) = &report.resolved_engine {
        diag.push(
            "engine",
            format!("{} (derived)", neutralize_controls(engine)),
            None,
        );
    }
    if let Some(canary) = &report.diagnostic_canary {
        let (label, style) = match canary.status {
            DiagnosticStatus::Pass => ("PASS", theme.ok),
            DiagnosticStatus::Skip => ("SKIP", theme.neutral),
            DiagnosticStatus::Failure => ("FAILURE", theme.error),
        };
        diag.push(
            "diagnostic canary",
            format!(
                "{} {}",
                theme.paint(style, label),
                neutralize_controls(&canary.detail)
            ),
            None,
        );
    }
    if let Some(log) = &report.processor_log {
        if log.degraded {
            diag.push(
                "processor log",
                "rotation DEGRADED (log writes bounded/dropped; see processor.log)",
                Some(theme.warn_bold),
            );
        }
    }
    if let Some(freshness) = &report.tick_freshness {
        let style = if freshness.stale {
            Some(theme.warn)
        } else if freshness.age_seconds.is_some() {
            Some(theme.ok)
        } else {
            Some(theme.neutral)
        };
        diag.push(
            "tick freshness",
            neutralize_controls(&freshness.describe()),
            style,
        );
    }
    if let Some(pricing) = &report.usd_pricing {
        for row in &pricing.models {
            let key = match &row.model {
                Some(model) => format!(
                    "usd pricing {} '{}'",
                    neutralize_controls(&row.label),
                    neutralize_controls(model)
                ),
                None => format!("usd pricing {}", neutralize_controls(&row.label)),
            };
            let source = neutralize_controls(&row.source);
            let style = if source.starts_with("stale") || source == "unresolved" {
                Some(theme.warn)
            } else {
                None
            };
            diag.push(key, source, style);
        }
    }
    if let Some(app) = &report.diagnostic_github_app {
        let (label, style) = match app.status {
            DiagnosticStatus::Pass => ("PASS", theme.ok),
            DiagnosticStatus::Skip => ("SKIP", theme.neutral),
            DiagnosticStatus::Failure => ("FAILURE", theme.error),
        };
        diag.push(
            "diagnostic github_app",
            format!(
                "{} {}",
                theme.paint(style, label),
                neutralize_controls(&app.detail)
            ),
            None,
        );
    }
    let diag_rendered = diag.render(caps, &theme);
    if !diag_rendered.is_empty() {
        out.push('\n');
        out.push_str(&theme.paint(theme.title, "Engine & Diagnostics"));
        out.push('\n');
        out.push_str(&diag_rendered);
    }

    let mut storage = KvBlock::new(2);
    if let Some(store) = &report.sqlite_store {
        if store.present {
            let qc = if store.quick_check_ok {
                theme.paint(theme.ok, "ok")
            } else {
                theme.paint(theme.error, "FAILED")
            };
            storage.push(
                "sqlite store",
                format!(
                    "state.db {}, wal {}, freelist {}/{} pages, auto_vacuum={}, quick_check={qc}",
                    format_bytes_iec(store.db_bytes),
                    format_bytes_iec(store.wal_bytes),
                    store.freelist_pages,
                    store.page_count,
                    neutralize_controls(&store.auto_vacuum_mode),
                ),
                None,
            );
        } else {
            storage.push("sqlite store", "not present", Some(theme.neutral));
        }
    }
    for class in &report.disk_classes {
        storage.push(
            neutralize_controls(&class.class),
            format_bytes_iec(class.bytes),
            None,
        );
    }
    let storage_rendered = storage.render(caps, &theme);
    if !storage_rendered.is_empty() {
        out.push('\n');
        out.push_str(&theme.paint(theme.title, "Storage"));
        out.push('\n');
        out.push_str(&storage_rendered);
    }

    out.push('\n');
    let (rail_style, badge_style, verdict_text) = match report.verdict {
        ReadinessVerdict::Ready => (theme.ok, theme.verdict_ok, "READY"),
        ReadinessVerdict::Unavailable => (theme.error, theme.verdict_err, "UNAVAILABLE"),
    };
    let badge = pill(caps, badge_style, verdict_text);
    let summary = format!("{} readiness", badge);
    out.push_str(&rail_block(rail_style, &[summary], caps, &theme));
    out
}
