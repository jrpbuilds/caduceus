//! Formatting helpers for IEC sizes, relative times, and OSC 8 hyperlinks.

use std::path::Path;

use anstyle::Style;
use chrono::{DateTime, Utc};

use super::caps::StreamCaps;
use super::sanitize::{is_terminal_hostile, neutralize_controls, sanitize_osc8_url};
use super::theme::{Glyphs, Theme};

/// Format a byte count using binary IEC units (`0 B`, `96.4 KiB`, `14.2 MiB`).
pub fn format_bytes_iec(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = KIB * 1024.0;
    const GIB: f64 = MIB * 1024.0;
    const TIB: f64 = GIB * 1024.0;

    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let b = bytes as f64;
    if b < MIB {
        format!("{:.1} KiB", b / KIB)
    } else if b < GIB {
        format!("{:.1} MiB", b / MIB)
    } else if b < TIB {
        format!("{:.1} GiB", b / GIB)
    } else {
        format!("{:.1} TiB", b / TIB)
    }
}

/// Format a timestamp relative to `now` (`12s ago`, `5m ago`, `in 18s`).
pub fn format_relative_time(ts: DateTime<Utc>, now: DateTime<Utc>) -> String {
    let delta = now.signed_duration_since(ts).num_seconds();
    if delta < 0 {
        return format!("in {}", format_span(delta.unsigned_abs()));
    }
    format!("{} ago", format_span(delta as u64))
}

/// Format a timestamp with both relative age and UTC wall time.
pub fn format_time_with_age(ts: DateTime<Utc>, now: DateTime<Utc>) -> String {
    format_time_with_age_sep(ts, now, Glyphs::UNICODE.dot)
}

/// Format a timestamp with both relative age and UTC wall time using `sep`.
pub fn format_time_with_age_sep(ts: DateTime<Utc>, now: DateTime<Utc>, sep: &str) -> String {
    format!(
        "{} {sep} {}",
        format_relative_time(ts, now),
        ts.format("%Y-%m-%d %H:%M:%SZ")
    )
}

fn format_span(seconds: u64) -> String {
    if seconds < 60 {
        format!("{seconds}s")
    } else if seconds < 3600 {
        format!("{}m", seconds / 60)
    } else if seconds < 86_400 {
        format!("{}h", seconds / 3600)
    } else {
        format!("{}d", seconds / 86_400)
    }
}

/// Emit an OSC 8 hyperlink terminated with ST (`\x1b\\`), never BEL (`\x07`).
///
/// Falls back to the styled neutralized label when hyperlinks are disabled or
/// `url` fails [`sanitize_osc8_url`].
pub fn format_hyperlink(caps: StreamCaps, url: &str, label: &str, style: Style) -> String {
    let safe_label = neutralize_controls(label);
    let theme = Theme::for_stream(caps);
    let rendered = theme.paint(style, &safe_label);
    if !caps.hyperlinks {
        return rendered;
    }
    let Some(safe_url) = sanitize_osc8_url(url) else {
        return rendered;
    };
    format!("\x1b]8;;{safe_url}\x1b\\{rendered}\x1b]8;;\x1b\\")
}

/// Emit an OSC 8 `file://` hyperlink when `caps.file_links` is enabled.
pub fn format_file_link(caps: StreamCaps, path: &Path, label: &str) -> String {
    let safe_label = neutralize_controls(label);
    if !caps.file_links {
        return safe_label;
    }
    let raw = path.display().to_string();
    if !raw.starts_with('/') || raw.chars().any(is_terminal_hostile) {
        return safe_label;
    }
    let encoded = percent_encode_path(&raw);
    let url = format!("file://{encoded}");
    format_hyperlink(caps, &url, &safe_label, Theme::for_stream(caps).link)
}

/// Derive a browser PR URL from `api_base`, `owner/repo`, and PR number.
///
/// Maps `api.github.com` to `https://github.com` and GHES
/// `https://host[/subpath]/api/v3` to `https://host[/subpath]`.
pub fn github_pr_url(api_base: &str, repo: &str, pr: u64) -> Option<String> {
    if pr == 0 {
        return None;
    }
    let (owner, name) = repo.split_once('/')?;
    if owner.is_empty() || name.is_empty() || name.contains('/') {
        return None;
    }
    if !repo
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '/' | '-' | '_' | '.'))
    {
        return None;
    }
    let parsed = url::Url::parse(api_base.trim()).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return None;
    }
    let host = parsed.host_str()?;
    let base = if host.eq_ignore_ascii_case("api.github.com") {
        "https://github.com".to_string()
    } else {
        let mut origin = format!("{}://{host}", parsed.scheme());
        if let Some(port) = parsed.port() {
            origin.push_str(&format!(":{port}"));
        }
        let path = parsed.path().trim_end_matches('/');
        let prefix = path
            .strip_suffix("/api/v3")
            .unwrap_or(path)
            .trim_end_matches('/');
        if !prefix.is_empty() {
            origin.push_str(prefix);
        }
        origin
    };
    let url = format!("{base}/{repo}/pull/{pr}");
    sanitize_osc8_url(&url)
}

fn percent_encode_path(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    for byte in path.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' => {
                out.push(byte as char);
            }
            _ => {
                out.push_str(&format!("%{byte:02X}"));
            }
        }
    }
    out
}
