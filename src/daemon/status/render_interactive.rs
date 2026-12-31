use chrono::Utc;

use crate::ui::format::{
    format_bytes_iec, format_file_link, format_hyperlink, format_relative_time,
    format_time_with_age_sep, github_pr_url,
};
use crate::ui::layout::{
    phase_chip_strip, pill, rail_block, section_header, wrap_hanging_ansi, KvBlock,
};
use crate::ui::measure::visible_width;
use crate::ui::{Glyphs, StreamCaps, Theme};

use super::render::tick_in_flight;
use super::types::{StatusDiagnostic, StatusReport};

/// Rule & Rail interactive renderer for `caduceus status`.
pub(super) fn render_human_interactive(
    report: &StatusReport,
    diagnostic: Option<&StatusDiagnostic>,
    caps: StreamCaps,
    api_base: Option<&str>,
) -> String {
    let theme = Theme::for_stream(caps);
    let glyphs = Glyphs::for_stream(caps);
    let now = Utc::now();
    let state_dir_str = report.state_dir.display().to_string();

    let mut out = section_header("caduceus status", Some(&state_dir_str), caps, &theme);

    if let Some(d) = diagnostic {
        match d {
            StatusDiagnostic::NoState => {
                out.push_str(&rail_block(
                    theme.warn,
                    &[format!(
                        "{} no state yet {} run `caduceus run` to bootstrap",
                        theme.paint(theme.warn_bold, glyphs.warn),
                        glyphs.dash
                    )],
                    caps,
                    &theme,
                ));
            }
            StatusDiagnostic::CorruptState { path, message } => {
                let badge = pill(caps, theme.verdict_err, "CORRUPT");
                out.push_str(&rail_block(
                    theme.error,
                    &[
                        format!(
                            "{badge} state_meta corrupt: {}",
                            theme.paint(theme.error, &path.display().to_string())
                        ),
                        theme.paint(theme.error, message),
                    ],
                    caps,
                    &theme,
                ));
            }
        }
        return out;
    }

    if report.state_corrupt {
        let badge = pill(caps, theme.verdict_err, "CORRUPT");
        out.push_str(&rail_block(
            theme.error,
            &[format!(
                "{badge} {}",
                theme.paint(
                    theme.error,
                    "STATE META CORRUPT — refusing to tick until cleared"
                )
            )],
            caps,
            &theme,
        ));
        out.push('\n');
    } else if tick_in_flight(report) {
        let badge = pill(caps, theme.verdict_warn, "IN FLIGHT");
        out.push_str(&rail_block(
            theme.warn,
            &[format!(
                "{badge} {} workers active {} finished/outcome reflect last completed tick",
                report.live_workers.len(),
                glyphs.dash
            )],
            caps,
            &theme,
        ));
        out.push('\n');
    } else {
        let (rail_style, badge_style, label) = match report.last_outcome {
            Some(o) if format!("{o:?}").eq_ignore_ascii_case("Failed") => {
                (theme.error, theme.verdict_err, "FAILED")
            }
            Some(_) => (theme.ok, theme.verdict_ok, "OK"),
            None => (theme.neutral, theme.neutral, "IDLE"),
        };
        let badge = pill(caps, badge_style, label);
        let summary = match report.last_tick_finished {
            Some(ts) => format!("{badge} last completed {}", format_relative_time(ts, now)),
            None => format!("{badge} no completed tick recorded"),
        };
        out.push_str(&rail_block(rail_style, &[summary], caps, &theme));
        out.push('\n');
    }

    let mut kv = KvBlock::new(2);
    kv.push("state dir", &state_dir_str, None);
    match report.last_tick_started {
        Some(ts) => kv.push(
            "last tick started",
            format_time_with_age_sep(ts, now, glyphs.dot),
            None,
        ),
        None => kv.push("last tick started", "-", Some(theme.neutral)),
    }
    match report.last_tick_finished {
        Some(ts) => kv.push(
            "last tick finished",
            format_time_with_age_sep(ts, now, glyphs.dot),
            None,
        ),
        None => kv.push("last tick finished", "-", Some(theme.neutral)),
    }
    match report.last_outcome {
        Some(o) => {
            let text = format!("{o:?}");
            let style = if text.eq_ignore_ascii_case("Failed") {
                Some(theme.error)
            } else {
                Some(theme.ok)
            };
            kv.push("last outcome", text, style);
        }
        None => kv.push("last outcome", "-", Some(theme.neutral)),
    }
    if let Some(status) = report.last_http_status {
        let style = if status >= 400 {
            Some(theme.warn)
        } else {
            None
        };
        kv.push("last http status", status.to_string(), style);
    }
    if let Some(next) = report.next_allowed_poll_at {
        kv.push(
            "next allowed poll",
            format_time_with_age_sep(next, now, glyphs.dot),
            None,
        );
    }
    if let Some(ref pool) = report.pool_state {
        let style = if pool.starts_with("saturated") {
            Some(theme.warn)
        } else if pool.starts_with("active") {
            Some(theme.active)
        } else {
            None
        };
        kv.push("pool state", pool, style);
    }
    if let Some(doctor) = &report.doctor {
        let badge_style = if doctor.verdict.eq_ignore_ascii_case("READY") {
            theme.ok
        } else {
            theme.error
        };
        kv.push(
            "doctor",
            format!(
                "{} (informational, {})",
                theme.paint(badge_style, &doctor.verdict),
                format_relative_time(doctor.generated_at, now)
            ),
            None,
        );
        if doctor.processor_log_degraded {
            kv.push("processor log", "rotation DEGRADED", Some(theme.warn_bold));
        }
    }
    out.push_str(&kv.render(caps, &theme));

    let total_reviews: u64 = report.review_phases.values().sum();
    out.push('\n');
    out.push_str(&theme.paint(
        theme.title,
        &format!("Reviews {} {total_reviews}", glyphs.dot),
    ));
    out.push('\n');
    out.push_str(&format!(
        "  {}\n",
        phase_chip_strip(&report.review_phases, caps, &theme)
    ));

    if let Some(doctor) = &report.doctor {
        if !doctor.disk_classes.is_empty() {
            out.push('\n');
            out.push_str(&theme.paint(theme.title, "Storage"));
            out.push('\n');
            let mut storage = KvBlock::new(2);
            for class in &doctor.disk_classes {
                storage.push(&class.class, format_bytes_iec(class.bytes), None);
            }
            out.push_str(&storage.render(caps, &theme));
        }
    }

    out.push('\n');
    out.push_str(&theme.paint(
        theme.title,
        &format!("Live workers {} {}", glyphs.dot, report.live_workers.len()),
    ));
    out.push('\n');
    if report.live_workers.is_empty() {
        out.push_str(&format!("  {}\n", theme.paint(theme.neutral, "(none)")));
    } else {
        for w in &report.live_workers {
            let freshness_style = if w.freshness == "stale" {
                theme.warn
            } else {
                theme.ok
            };
            let issue_rendered = render_worker_issue(caps, &theme, api_base, &w.issue);
            let age = format_relative_time(w.updated_at, now);
            let line = format!(
                "  {} {}  {issue_rendered}  {} {}  {}  {}",
                theme.paint(theme.active, glyphs.active),
                theme.paint(theme.key, &w.run_id),
                theme.paint(theme.key, "pid"),
                w.pid,
                theme.paint(freshness_style, &w.freshness),
                theme.paint(theme.neutral, &age),
            );
            if visible_width(&line) <= caps.width {
                out.push_str(&line);
            } else {
                out.push_str(&wrap_hanging_ansi(&line, caps.width, 4));
            }
            out.push('\n');
            let transcript_str = w.transcript_path.display().to_string();
            let transcript_link = format_file_link(caps, &w.transcript_path, &transcript_str);
            let sub = format!(
                "    {} {} {transcript_link}",
                theme.paint(theme.neutral, glyphs.branch),
                theme.paint(theme.key, "transcript"),
            );
            if visible_width(&sub) <= caps.width {
                out.push_str(&sub);
            } else {
                out.push_str(&wrap_hanging_ansi(&sub, caps.width, 6));
            }
            out.push('\n');
        }
    }

    if !report.diagnostics.is_empty() {
        out.push('\n');
        out.push_str(&theme.paint(theme.title, "Diagnostics"));
        out.push('\n');
        let lines: Vec<String> = report
            .diagnostics
            .iter()
            .map(|note| format!("{} {}", theme.paint(theme.warn, glyphs.warn), note))
            .collect();
        out.push_str(&rail_block(theme.warn, &lines, caps, &theme));
    }

    if !report.recent_errors.is_empty() {
        out.push('\n');
        out.push_str(&theme.paint(theme.title, "Recent errors"));
        out.push('\n');
        let lines: Vec<String> = report
            .recent_errors
            .iter()
            .map(|err| {
                format!(
                    "{} {}",
                    theme.paint(theme.error, glyphs.fail),
                    theme.paint(theme.error, err)
                )
            })
            .collect();
        out.push_str(&rail_block(theme.error, &lines, caps, &theme));
    }

    out
}

fn render_worker_issue(
    caps: StreamCaps,
    theme: &Theme,
    api_base: Option<&str>,
    issue: &str,
) -> String {
    if let Some(base) = api_base {
        if let Some((repo, pr_part)) = issue.split_once('#') {
            let pr_digits = pr_part
                .strip_prefix("pr/")
                .unwrap_or(pr_part)
                .split('@')
                .next()
                .unwrap_or("");
            if let Ok(pr) = pr_digits.parse::<u64>() {
                if let Some(url) = github_pr_url(base, repo, pr) {
                    return format_hyperlink(caps, &url, issue, theme.link);
                }
            }
        }
    }
    issue.to_string()
}
