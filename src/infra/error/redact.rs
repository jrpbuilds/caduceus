/// Process-wide registry of resolved credential *values* (R04 /
/// Phase 1 B11): name-based needles catch `NAME=value` shapes, but
/// a gateway echoing a bare `invalid api key sk-…` leaks the value
/// itself. Resolved secrets (LLM key at config load / client
/// construction, GitHub token at client construction) register
/// here once; both `scrub` and logging `redact` consult it.
/// Values under 8 chars are ignored so short/common strings
/// cannot deface unrelated text. The LLM key is process-static;
/// token rotation re-registers (stale values stay harmless —
/// they still must never print).
static SECRET_VALUE_REGISTRY: std::sync::OnceLock<std::sync::Mutex<Vec<String>>> =
    std::sync::OnceLock::new();

fn secret_value_registry() -> &'static std::sync::Mutex<Vec<String>> {
    SECRET_VALUE_REGISTRY.get_or_init(|| std::sync::Mutex::new(Vec::new()))
}

/// Register a resolved credential value for redaction by `scrub`
/// and logging `redact`. No-op for values shorter than 8 chars or
/// already registered.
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

/// Replace every registered secret value in `text` with
/// `<redacted>`, longest first so overlapping values cannot
/// partially survive.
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

/// Replace recognised credential names with `<redacted>` so the
/// returned string is safe to render through `Debug` (and any
/// downstream `tracing` panic message or test failure message).
///
/// The deny-list mirrors the worker-env-allowlist contract: the
/// three canonical credential variables and any prefix wildcard
/// that would expose them. The function is intentionally a
/// standalone helper so every error path that wants to surface a
/// string can apply it.
pub fn scrub(value: &str) -> String {
    if value.is_empty() {
        return value.to_string();
    }
    // Env-file path pattern (`caduceus_env_*.env`): the
    // daemon-private env file holds the assembled worker environment
    // at rest, so its path is never loggable content — replace the
    // whole token before any other scrubbing.
    let mut scrubbed = redact_env_file_paths(value);
    // Value pass first (B11): a bare echoed secret must go before
    // the name-based pass shapes the surrounding text.
    scrubbed = redact_registered_values(&scrubbed);
    for needle in [
        "GITHUB_TOKEN",
        "CADUCEUS_GITHUB_TOKEN",
        "GH_TOKEN",
        "CADUCEUS_LLM_API_KEY",
        "CADUCEUS_GITHUB_APP_PRIVATE_KEY",
    ] {
        let mut search_from = 0usize;
        while let Some(pos) = scrubbed[search_from..].find(needle) {
            let abs = search_from + pos;
            // Boundary check on the left so ``MY_GITHUB_TOKEN`` is
            // not matched.
            if abs > 0 {
                let prev = scrubbed.as_bytes()[abs - 1];
                if prev.is_ascii_alphanumeric() || prev == b'_' {
                    search_from = abs + needle.len();
                    continue;
                }
            }
            let after = abs + needle.len();
            let mut cursor = after;
            while cursor < scrubbed.len() && scrubbed.as_bytes()[cursor] == b' ' {
                cursor += 1;
            }
            if cursor < scrubbed.len() && scrubbed.as_bytes()[cursor] == b'=' {
                cursor += 1;
                while cursor < scrubbed.len() && scrubbed.as_bytes()[cursor] == b' ' {
                    cursor += 1;
                }
            }
            let value_start = cursor;
            let value_end = advance_to_end_of_value(&scrubbed, value_start);
            scrubbed.replace_range(value_start..value_end, "<redacted>");
            search_from = value_start + "<redacted>".len();
        }
    }
    scrubbed
}

/// Replace every `caduceus_env_*.env` path token with `<redacted>`
///. The env file carries the assembled OCI environment
/// at rest, so its path must never be mistaken for loggable content;
/// only the random file name is replaced — the daemon-private run
/// directory prefix carries no secret. A `caduceus_env_` prefix whose
/// `.env` suffix never arrives is redacted to the end of the token.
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
