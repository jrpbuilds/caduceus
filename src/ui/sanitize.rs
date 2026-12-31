//! Sanitization of untrusted text and URLs before terminal output.

use std::path::{Path, PathBuf};

/// Replace terminal-hostile characters with `?` so untrusted text cannot
/// inject ANSI/OSC escape sequences, line splits, or bidi visual reordering.
pub fn neutralize_controls(value: &str) -> String {
    value
        .chars()
        .map(|ch| if is_terminal_hostile(ch) { '?' } else { ch })
        .collect()
}

/// True for Cc controls, Zl/Zp line/paragraph separators, and Cf format/bidi
/// code points that must not reach a terminal or line-oriented stream verbatim.
pub fn is_terminal_hostile(c: char) -> bool {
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

/// Neutralize a filesystem path the way human renderers display it.
pub fn neutralize_path(path: &Path) -> PathBuf {
    PathBuf::from(neutralize_controls(&path.display().to_string()))
}

/// Validate a URL for embedding inside an OSC 8 hyperlink sequence.
///
/// Allows only `http://`, `https://`, and `file://` schemes and rejects any
/// control character, whitespace, or bidi format code point.
pub fn sanitize_osc8_url(url: &str) -> Option<String> {
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
        .or_else(|| url.strip_prefix("file://"))?;
    if rest.is_empty() {
        return None;
    }
    if url
        .chars()
        .any(|ch| is_terminal_hostile(ch) || ch.is_whitespace())
    {
        return None;
    }
    Some(url.to_string())
}
