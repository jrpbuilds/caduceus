//! Pretty TTY renderer for `tracing_subscriber` JSON log lines.

use std::collections::BTreeSet;
use std::path::Path;

use serde_json::Value;

use super::caps::StreamCaps;
use super::layout::{rule, wrap_hanging_ansi};
use super::measure::visible_width;
use super::sanitize::neutralize_controls;
use super::theme::{Glyphs, Theme};

/// True when parsed JSON log lines span two or more distinct UTC calendar days.
pub fn is_multi_day(lines: &[String]) -> bool {
    let mut dates: BTreeSet<String> = BTreeSet::new();
    for line in lines {
        if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(line) {
            if let Some(ts) = map.get("timestamp").and_then(Value::as_str) {
                if let Some(day) = ts.get(..10) {
                    if day.is_ascii() {
                        dates.insert(day.to_string());
                        if dates.len() >= 2 {
                            return true;
                        }
                    }
                }
            }
        }
    }
    false
}

/// Header + hairline rule emitted above interactive non-follow `logs` output.
pub fn render_log_header(path: &Path, count: usize, caps: StreamCaps) -> String {
    let theme = Theme::for_stream(caps);
    let glyphs = Glyphs::for_stream(caps);
    let safe_path = neutralize_controls(&path.display().to_string());
    let mut out = format!(
        "{} {} {} {} {}\n",
        theme.paint(theme.title, "caduceus logs"),
        theme.paint(theme.neutral, glyphs.dot),
        theme.paint(theme.neutral, &safe_path),
        theme.paint(theme.neutral, glyphs.dot),
        theme.paint(theme.neutral, &format!("{count} lines"))
    );
    out.push_str(&rule(caps.width, caps, &theme));
    out.push('\n');
    out
}

/// Footer hint emitted below interactive non-follow `logs` output.
pub fn render_log_footer(caps: StreamCaps) -> String {
    let theme = Theme::for_stream(caps);
    format!(
        "{}\n",
        theme.paint(
            theme.neutral,
            "tip: pass --raw or pipe to jq for raw JSON lines"
        )
    )
}

/// Format one log line for interactive terminal display.
///
/// Non-JSON lines pass through neutralized verbatim and are never dropped.
pub fn format_log_line(raw: &str, caps: StreamCaps, multi_day: bool) -> String {
    let Ok(Value::Object(map)) = serde_json::from_str::<Value>(raw) else {
        return neutralize_controls(raw);
    };
    // Require at least one tracing-subscriber hallmark so arbitrary JSON blobs
    // stay readable verbatim instead of rendering blank fields.
    if !map.contains_key("level") && !map.contains_key("fields") {
        return neutralize_controls(raw);
    }

    let theme = Theme::for_stream(caps);
    let ts_raw = map.get("timestamp").and_then(Value::as_str).unwrap_or("");
    let ts = format_log_timestamp(ts_raw, multi_day);
    let level_raw = map.get("level").and_then(Value::as_str).unwrap_or("INFO");
    let level_upper = neutralize_controls(level_raw).to_ascii_uppercase();
    let (level_padded, level_style) = match level_upper.as_str() {
        "ERROR" => ("ERROR", theme.error),
        "WARN" => ("WARN ", theme.warn),
        "INFO" => ("INFO ", theme.active),
        "DEBUG" => ("DEBUG", theme.neutral),
        "TRACE" => ("TRACE", theme.neutral),
        _ => (level_upper.as_str(), theme.neutral),
    };
    let target_raw = map.get("target").and_then(Value::as_str).unwrap_or("");
    let short_target = short_target_name(&neutralize_controls(target_raw));

    let mut message = String::new();
    let mut extras: Vec<String> = Vec::new();
    if let Some(Value::Object(fields)) = map.get("fields") {
        if let Some(msg) = fields.get("message") {
            message = neutralize_controls(&json_scalar(msg));
        }
        for (key, value) in fields {
            if key == "message" {
                continue;
            }
            let safe_key = neutralize_controls(key);
            let safe_val = neutralize_controls(&json_scalar(value));
            extras.push(format!("{}={safe_val}", theme.paint(theme.key, &safe_key)));
        }
    }
    if let Some(Value::Object(span)) = map.get("span") {
        if let Some(name) = span.get("name").and_then(Value::as_str) {
            let safe_name = neutralize_controls(name);
            extras.push(format!("{}={safe_name}", theme.paint(theme.key, "span")));
        }
    }

    let mut prefix_parts: Vec<String> = Vec::new();
    if !ts.is_empty() {
        prefix_parts.push(theme.paint(theme.key, &ts));
    }
    prefix_parts.push(theme.paint(level_style, level_padded));
    if !short_target.is_empty() {
        prefix_parts.push(theme.paint(theme.neutral, &short_target));
    }
    let prefix = format!("{}  ", prefix_parts.join(" "));
    let hang = visible_width(&prefix);

    let rendered_msg = if level_upper == "ERROR" && !message.is_empty() {
        theme.paint(theme.title, &message)
    } else {
        message
    };

    let mut body_parts: Vec<String> = Vec::new();
    if !rendered_msg.is_empty() {
        body_parts.push(rendered_msg);
    }
    if !extras.is_empty() {
        body_parts.push(extras.join(" "));
    }
    let full = format!("{prefix}{}", body_parts.join("  "));
    if visible_width(&full) <= caps.width {
        full
    } else {
        wrap_hanging_ansi(&full, caps.width, hang)
    }
}

fn format_log_timestamp(ts: &str, multi_day: bool) -> String {
    let safe = neutralize_controls(ts);
    let bytes = safe.as_bytes();
    if let (Some(date), Some(time), Some(b'-'), Some(b'T')) = (
        safe.get(5..10),
        safe.get(11..19),
        bytes.get(4),
        bytes.get(10),
    ) {
        if date.is_ascii() && time.is_ascii() {
            if multi_day {
                return format!("{date} {time}");
            }
            return time.to_string();
        }
    }
    safe
}

fn short_target_name(target: &str) -> String {
    let stripped = target.strip_prefix("caduceus::").unwrap_or(target);
    let segments: Vec<&str> = stripped.split("::").collect();
    if segments.len() > 2 {
        segments[segments.len() - 2..].join("::")
    } else {
        stripped.to_string()
    }
}

fn json_scalar(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}
