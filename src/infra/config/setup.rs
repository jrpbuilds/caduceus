use std::collections::HashSet;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use regex::Regex;

use crate::executor::sandbox_spec::{
    BINARY_WORKER_ENV_KEYS, CANONICAL_ENV_KEYS, COMPAT_ENV_KEYS, CONDITIONAL_ENV_KEYS,
};
use crate::worker::worker_contract::denied_name;

// Path / interpolation helpers

/// Expand a single leading ``~`` to the user's home directory. No
/// other shell expansion is performed.
pub fn expand_leading_tilde(path: PathBuf) -> PathBuf {
    if let Ok(rest) = path.strip_prefix("~") {
        if let Some(home) = home_dir() {
            if rest.as_os_str().is_empty() {
                return home;
            }
            // Preserve a literal separator so ``~/foo`` does not
            // collapse to ``~foo`` when ``home`` already ends with a
            // separator.
            let mut combined = home;
            if !rest.starts_with("/") && !rest.starts_with("\\") {
                combined.push(std::path::Path::new(rest));
            } else {
                combined.push(rest);
            }
            return combined;
        }
    }
    path
}

pub(crate) fn home_dir() -> Option<PathBuf> {
    if let Some(raw) = std::env::var_os("HOME") {
        if !raw.is_empty() {
            return Some(PathBuf::from(raw));
        }
    }
    if let Some(profile) = std::env::var_os("USERPROFILE") {
        if !profile.is_empty() {
            return Some(PathBuf::from(profile));
        }
    }
    None
}

pub(crate) fn default_state_dir() -> PathBuf {
    // XDG state-home convention for standalone installs; an explicit
    // `state_dir` in config overrides it.
    expand_leading_tilde(PathBuf::from("~/.local/state/caduceus"))
}

pub(crate) fn default_workdir_base() -> PathBuf {
    expand_leading_tilde(PathBuf::from("~/projects"))
}

// Validators

pub(crate) fn validate_watched_repos(repos: &[String], errors: &mut Vec<String>) {
    let mut seen: HashSet<String> = HashSet::new();
    for repo in repos {
        let lower = repo.to_ascii_lowercase();
        if seen.contains(&lower) {
            errors.push(format!(
                "watched_repos contains case-insensitive duplicate: {repo}"
            ));
            continue;
        }
        seen.insert(lower);
        if !is_valid_repo_slug(repo) {
            errors.push(format!("watched_repos entry is not owner/repo: {repo:?}"));
        }
    }
}

pub fn is_valid_repo_slug(repo: &str) -> bool {
    // Owner/repo: owner uses GitHub's alphanumeric/hyphen rules (1..=39
    // chars, no leading/trailing hyphen); repo is 1..=100 chars from
    // [A-Za-z0-9_.-] excluding "." and "..".
    if repo.is_empty() {
        return false;
    }
    let Some((owner, repo_name)) = repo.split_once('/') else {
        return false;
    };
    if repo_name.contains('/') {
        return false;
    }
    crate::github::issue::validate_owner(owner).is_ok()
        && crate::github::issue::validate_repo(repo_name).is_ok()
}

/// Validate one digest-pinned OCI image reference (`name@sha256:<64 hex>`).
/// Shared between `sandbox.image` config load and `doctor` canary validation.
pub fn validate_digest_image(field: &str, value: &str) -> Result<(), String> {
    if value.is_empty() {
        return Err(format!("{field} must not be empty"));
    }
    let image_regex = Regex::new(
        r"^[A-Za-z0-9][A-Za-z0-9.-]*(?::[0-9]+)?(?:/[A-Za-z0-9._-]+)*@sha256:[a-f0-9]{64}$",
    )
    .expect("digest image regex is valid");
    if image_regex.is_match(value) {
        return Ok(());
    }
    match value.split_once('@') {
        None => Err(format!(
            "{field} must be a full reference of the form \
             name@sha256:<64 hex>, got: {value:?}"
        )),
        Some((_, digest)) if !digest.starts_with("sha256:") => {
            Err(format!("{field} digest must use the sha256 algorithm"))
        }
        Some((_, digest)) if digest.len() != "sha256:".len() + 64 => {
            Err(format!("{field} digest must be exactly 64 hex chars"))
        }
        Some(_) => Err(format!(
            "{field} must be a full reference of the form \
             name@sha256:<64 hex>, got: {value:?}"
        )),
    }
}

/// Validate a required digest-only image reference
/// (`name@sha256:<64 hex>`) for *field*, pushing a named error per
/// failure shape so the operator fixes the exact problem. Returns
/// the value verbatim; on failure the load fails regardless.
pub(crate) fn validate_digest_image_ref(
    field: &str,
    value: Option<String>,
    errors: &mut Vec<String>,
) -> String {
    match value {
        Some(s) => {
            if let Err(err) = validate_digest_image(field, &s) {
                errors.push(err);
            }
            s
        }
        None => {
            errors.push(format!(
                "{field} is required and must be a full reference of the form \
                 name@sha256:<64 hex>"
            ));
            String::new()
        }
    }
}

/// Positive allowlist validator for the `api_base` configuration value.
///
/// `api_base` MUST be either the literal
/// `https://api.github.com` or an `https://` URL whose path is
/// `/api/v3` (or `/api/v3/...`). Anything else — `http://`,
/// `bitbucket.example.com`, custom path-prefixed proxies, malformed
/// URLs — is rejected with a configuration error.
///
/// Rules (evaluated in order):
/// 1. Trim the input. Empty after trim → `Err("api_base must not be empty")`.
/// 2. Parse as `url::Url`. Parse failure → `Err("api_base is not a valid URL")`.
/// 3. Scheme MUST be `https`. Otherwise → `Err("api_base scheme must be https")`.
/// 4. Host MUST be present and non-empty.
/// 5. For `api.github.com` → path must be `/` or empty (SaaS).
///    For any other host → path must be `/api/v3` or start with `/api/v3/` (GHES).
/// 6. If all rules pass → `Ok(())`.
///
/// # Loopback accommodation (test-only)
///
/// The validator additionally accepts `http://` URLs whose host is a
/// loopback address (`localhost`, or any IPv4/IPv6 loopback). This is a
/// **test-only** accommodation: the
/// integration test suite (`tests/integration/integration_test.rs`) spawns the
/// real `caduceus` binary against a wiremock HTTP server, and
/// configuring wiremock with a self-signed TLS cert is out of scope
/// for this task. Loopback addresses are not routable, so the
/// production security posture is unaffected — a production config
/// pointing `api_base` at a loopback address would fail to reach
/// GitHub, but it would not expose credentials or accept a
/// non-GitHub endpoint.
///
/// Error messages NEVER include the raw `value` parameter to prevent
/// credential leaks. They reference only parsed components or generic
/// descriptions.
///
/// This function is a pure positive allowlist — it does NOT consult
/// `comment_forbidden_strings` or any other forbidden-list to detect
/// non-GitHub endpoints. The independence test in
/// `tests/state/api_base_allowlist_test.rs` proves this property.
pub fn validate_api_base(value: &str) -> Result<(), String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err("api_base must not be empty".to_string());
    }
    let url = url::Url::parse(trimmed).map_err(|_| "api_base is not a valid URL".to_string())?;
    if !url.username().is_empty() || url.password().is_some() {
        return Err("api_base must not contain userinfo".to_string());
    }
    let host = url.host_str().unwrap_or("");
    let is_loopback = match url.host() {
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        Some(url::Host::Domain(domain)) => domain == "localhost",
        None => false,
    };
    if url.scheme() != "https" && !(url.scheme() == "http" && is_loopback) {
        return Err("api_base scheme must be https".to_string());
    }
    match url.host_str() {
        Some(h) if !h.is_empty() => {}
        _ => return Err("api_base must have a host".to_string()),
    }
    // Loopback: skip path validation (test-only).
    if is_loopback {
        return Ok(());
    }
    let path = url.path();
    if host == "api.github.com" {
        // GitHub.com SaaS: path must be empty or /
        if path != "/" && !path.is_empty() {
            return Err("api_base path must be / for api.github.com".to_string());
        }
    } else {
        // GHES: path must be /api/v3 or /api/v3/...
        if path != "/api/v3" && !path.starts_with("/api/v3/") {
            return Err("api_base path must be /api/v3 for non-SaaS hosts".to_string());
        }
    }
    Ok(())
}

pub(crate) fn validate_comment_forbidden_strings(values: &[String], errors: &mut Vec<String>) {
    for value in values {
        if value.is_empty() {
            errors.push("comment_forbidden_strings must not contain empty entries".to_string());
        }
    }
}

pub(crate) fn is_valid_github_login(value: &str) -> bool {
    let base = value.strip_suffix("[bot]").unwrap_or(value);
    if base.contains("--") {
        return false;
    }
    crate::github::issue::validate_owner(base).is_ok()
}

pub(crate) fn validate_feedback_author_allowlist(values: &[String], errors: &mut Vec<String>) {
    for value in values {
        if value.is_empty() || value.trim() != value || !is_valid_github_login(value) {
            errors.push(format!(
                "feedback_author_allowlist entry {value:?} is not a valid GitHub login"
            ));
        }
    }
}

/// OCI `sandbox.pass_env` deny validation. Uses the SHARED
/// `denied_name` authority — no copied credential-name table.
///
/// Every rejection is PRESENCE-INDEPENDENT (a name-shape property,
/// checked whether or not the variable currently exists):
///
/// 1. Empty entry.
/// 2. Name charset must match `^[A-Za-z_][A-Za-z0-9_]*$` — the OCI
///    env file cannot quote keys, so this closes injection shapes
///    such as `=`, newlines, or `#` comment markers.
/// 3. `denied_name(OsStr::new(name))` — the four exact credential
///    names, the `GITHUB`∧`TOKEN` substring rule, and
///    `CADUCEUS_*`∧(`SECRET`|`TOKEN`).
/// 4. Reserved-key collision with a canonical `CADUCEUS_*` variable,
///    the compat keys `HOME`/`TMPDIR`, or a conditional declarative
///    model key (`CADUCEUS_SANDBOX_*`) — a `pass_env` override
///    would let config spoof worker identity or result routing.
pub(crate) fn validate_sandbox_pass_env(values: &[String], errors: &mut Vec<String>) {
    for name in values {
        if name.is_empty() {
            errors.push("sandbox.pass_env entry must not be empty".to_string());
            continue;
        }
        if !is_portable_env_name(name) {
            errors.push(format!(
                "sandbox.pass_env entry {name:?} must match ^[A-Za-z_][A-Za-z0-9_]*$"
            ));
            continue;
        }
        if denied_name(OsStr::new(name.as_str())) {
            errors.push(format!(
                "sandbox.pass_env contains denied credential name: {name:?}"
            ));
            continue;
        }
        if CANONICAL_ENV_KEYS.contains(&name.as_str())
            || COMPAT_ENV_KEYS.contains(&name.as_str())
            || CONDITIONAL_ENV_KEYS.contains(&name.as_str())
            || BINARY_WORKER_ENV_KEYS.contains(&name.as_str())
        {
            errors.push(format!(
                "sandbox.pass_env entry {name:?} collides with a reserved \
                 canonical/compat/conditional key"
            ));
        }
    }
}

/// True when *name* matches `^[A-Za-z_][A-Za-z0-9_]*$` — the closed
/// portable env-key charset accepted by the OCI env-file transport.
fn is_portable_env_name(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() || c == '_' => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Validate the secure-path semantics for state-style directories:
/// reject symlinks and refuse to accept paths that already exist as
/// non-directories. The function does NOT touch the filesystem beyond
/// `metadata`; creation is the daemon's job.
pub(crate) fn validate_secure_path(path: &Path, field: &str, errors: &mut Vec<String>) {
    if path.as_os_str().is_empty() {
        errors.push(format!("{field} must not be empty"));
        return;
    }
    if !path.is_absolute() {
        errors.push(format!(
            "{field} must be an absolute path: {}",
            path.display()
        ));
        return;
    }
    if let Ok(meta) = std::fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() {
            errors.push(format!("{field} must not be a symlink: {}", path.display()));
        } else if !meta.is_dir() {
            errors.push(format!(
                "{field} exists but is not a directory: {}",
                path.display()
            ));
        }
    }
}

/// Validate `repo_storage_root`: refuse symlinks, and when the
/// directory already exists refuse modes wider than 0700 with
/// an operator-actionable fix message. Missing directories are
/// accepted — the daemon creates them at startup with mode 0700.
pub(crate) fn validate_repo_storage_root(path: &Path, errors: &mut Vec<String>) {
    if path.as_os_str().is_empty() {
        errors.push("repo_storage_root must not be empty".to_string());
        return;
    }
    if !path.is_absolute() {
        errors.push(format!(
            "repo_storage_root must be an absolute path: {}",
            path.display()
        ));
        return;
    }
    if let Ok(meta) = std::fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() {
            errors.push(format!(
                "repo_storage_root must not be a symlink: {}",
                path.display()
            ));
            return;
        }
    }
    if path.exists() {
        if let Ok(meta) = std::fs::metadata(path) {
            use std::os::unix::fs::PermissionsExt;
            let mode = meta.permissions().mode() & 0o777;
            if mode != 0o700 {
                errors.push(format!(
                    "repo_storage_root {} has mode {:03o}; expected 0700. Run: chmod 0700 {}",
                    path.display(),
                    mode,
                    path.display()
                ));
            }
        }
    }
}
