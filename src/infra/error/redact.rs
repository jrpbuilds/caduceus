/// Process-wide registry of resolved credential *values*: name-based
/// needles catch `NAME=value` shapes, but a gateway echoing a bare
/// key leaks the value itself. Resolved secrets register once at
/// config/client construction; values under 8 chars are ignored so
/// short/common strings cannot deface unrelated text. Rotation
/// re-registers; stale values stay registered and must never print.
static SECRET_VALUE_REGISTRY: std::sync::OnceLock<std::sync::Mutex<Vec<String>>> =
    std::sync::OnceLock::new();

fn secret_value_registry() -> &'static std::sync::Mutex<Vec<String>> {
    SECRET_VALUE_REGISTRY.get_or_init(|| std::sync::Mutex::new(Vec::new()))
}

/// Register a resolved credential value; no-op under 8 chars or if already registered.
pub fn register_secret_value(value: &str) {
    if value.len() < 8 {
        return;
    }
    if let Ok(mut registry) = secret_value_registry().lock() {
        if !registry.iter().any(|existing| existing == value) {
            registry.push(value.to_string());
        }
    }
}

/// Replace registered values longest-first, so overlaps cannot partially survive.
pub fn redact_registered_values(text: &str) -> String {
    let values: Vec<String> = match secret_value_registry().lock() {
        Ok(registry) => registry.clone(),
        Err(_) => return text.to_string(),
    };
    if values.is_empty() {
        return text.to_string();
    }
    let mut ordered = values;
    ordered.sort_by_key(|value| std::cmp::Reverse(value.len()));
    let mut redacted = text.to_string();
    for value in &ordered {
        if redacted.contains(value.as_str()) {
            redacted = redacted.replace(value.as_str(), "<redacted>");
        }
    }
    redacted
}

/// Canonical credential names scrubbed from logs, Debug, and error text.
const SCRUB_NEEDLES: &[&str] = &[
    "GITHUB_TOKEN",
    "CADUCEUS_GITHUB_TOKEN",
    "GH_TOKEN",
    "CADUCEUS_LLM_API_KEY",
    "CADUCEUS_WORKER_LLM_API_KEY",
    "CADUCEUS_GITHUB_APP_PRIVATE_KEY",
];

/// Replace recognised credential values with `<redacted>`; safe for
/// `Debug`/logs. The deny-list mirrors the worker-env allowlist.
/// Shared by [`crate::infra::logging::redact`].
pub fn scrub(value: &str) -> String {
    if value.is_empty() {
        return value.to_string();
    }
    // Env-file path first: the daemon-private env file's path is never loggable.
    let mut scrubbed = redact_env_file_paths(value);
    // Value pass first: a bare echoed secret must go before name-based redaction.
    scrubbed = redact_registered_values(&scrubbed);
    for needle in SCRUB_NEEDLES {
        scrubbed = redact_needle_assignments(&scrubbed, needle);
    }
    redact_token_shapes(&scrubbed)
}

fn redact_needle_assignments(input: &str, needle: &str) -> String {
    let mut scrubbed = input.to_string();
    let mut search_from = 0usize;
    while let Some(pos) = scrubbed[search_from..].find(needle) {
        let abs = search_from + pos;
        // Left boundary check: do not match `MY_GITHUB_TOKEN`.
        if abs > 0 {
            let prev = scrubbed.as_bytes()[abs - 1];
            if prev.is_ascii_alphanumeric() || prev == b'_' {
                search_from = abs + needle.len();
                continue;
            }
        }
        let after = abs + needle.len();
        let mut cursor = after;
        // JSON/quoted keys close the name before the separator: `"KEY": "val"`.
        if cursor < scrubbed.len() && matches!(scrubbed.as_bytes()[cursor], b'"' | b'\'') {
            cursor += 1;
        }
        while cursor < scrubbed.len() && scrubbed.as_bytes()[cursor] == b' ' {
            cursor += 1;
        }
        if cursor < scrubbed.len() && matches!(scrubbed.as_bytes()[cursor], b'=' | b':') {
            cursor += 1;
            while cursor < scrubbed.len() && scrubbed.as_bytes()[cursor] == b' ' {
                cursor += 1;
            }
        }
        let value_start = cursor;
        let value_end = advance_to_end_of_value(&scrubbed, value_start);
        if value_end > value_start {
            scrubbed.replace_range(value_start..value_end, "<redacted>");
            search_from = value_start + "<redacted>".len();
        } else {
            search_from = after;
        }
    }
    scrubbed
}

/// Bare token shapes and URL userinfo survive name-based scrub when
/// they appear under a non-credential key (git stderr, result output).
fn redact_token_shapes(text: &str) -> String {
    static SHAPES: std::sync::OnceLock<Vec<regex::Regex>> = std::sync::OnceLock::new();
    let shapes = SHAPES.get_or_init(|| {
        [
            r"(?:ghp|gho|ghu|ghs|ghr)_[A-Za-z0-9_]{8,}",
            r"github_pat_[A-Za-z0-9_]{8,}",
            r"glpat-[A-Za-z0-9_-]{8,}",
            r"sk-[A-Za-z0-9_-]{8,}",
            r"sk_live_[A-Za-z0-9]{8,}",
            r"AIza[0-9A-Za-z_-]{8,}",
            r"AKIA[0-9A-Z]{16}",
            r"ASIA[0-9A-Z]{16}",
            r"xox[baprs]-[A-Za-z0-9-]{10,}",
            r"xoxe\.[A-Za-z0-9-]{10,}",
            r"xapp-[A-Za-z0-9-]{10,}",
            r"(?i)\bBearer\s+\S{8,}",
            r"(?i)\bAuthorization\s*:\s*Basic\s+\S{8,}",
        ]
        .iter()
        .map(|pattern| regex::Regex::new(pattern).expect("scrub token shape must compile"))
        .collect()
    });
    let mut out = text.to_string();
    for shape in shapes {
        out = replace_regex_with_marker(&out, shape, "<redacted>");
    }
    redact_url_userinfo(&out, "<redacted>")
}

fn replace_regex_with_marker(text: &str, regex: &regex::Regex, marker: &str) -> String {
    if !regex.is_match(text) {
        return text.to_string();
    }
    regex.replace_all(text, marker).into_owned()
}

fn redact_url_userinfo(text: &str, marker: &str) -> String {
    static URL_USERINFO: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let regex = URL_USERINFO.get_or_init(|| {
        regex::Regex::new(r"([A-Za-z][A-Za-z0-9+.-]*://)([^/\s:@]+):([^/\s@]+)@")
            .expect("URL userinfo pattern must compile")
    });
    if !regex.is_match(text) {
        return text.to_string();
    }
    regex
        .replace_all(text, |caps: &regex::Captures| {
            format!("{}{}:{}@", &caps[1], &caps[2], marker)
        })
        .into_owned()
}

/// Replace every `caduceus_env_*.env` token: the env file holds the
/// assembled OCI environment at rest, so its path is never loggable.
/// An unterminated `caduceus_env_` prefix redacts to the token end.
fn redact_env_file_paths(value: &str) -> String {
    const NEEDLE: &str = "caduceus_env_";
    const SUFFIX: &str = ".env";
    let mut out = value.to_string();
    let mut search_from = 0usize;
    while let Some(pos) = out[search_from..].find(NEEDLE) {
        let start = search_from + pos;
        let end = match out[start..].find(SUFFIX) {
            Some(rel) => start + rel + SUFFIX.len(),
            None => out.len(),
        };
        out.replace_range(start..end, "<redacted>");
        search_from = start + "<redacted>".len();
    }
    out
}

fn advance_to_end_of_value(s: &str, start: usize) -> usize {
    let bytes = s.as_bytes();
    if start >= bytes.len() {
        return start;
    }
    let first = bytes[start];
    if first == b'"' || first == b'\'' {
        let quote = first;
        let mut i = start + 1;
        while i < bytes.len() {
            if bytes[i] == b'\\' && i + 1 < bytes.len() {
                i += 2;
                continue;
            }
            if bytes[i] == quote {
                return i + 1;
            }
            i += 1;
        }
        return bytes.len();
    }
    let mut i = start;
    while i < bytes.len() {
        match bytes[i] {
            b' ' | b'\t' | b'\n' | b'\r' | b',' | b';' | b'}' | b']' => break,
            _ => i += 1,
        }
    }
    i
}
