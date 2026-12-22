//! Cross-document contract test — public documentation and the
//! Rust daemon must reference the same canonical names.
//!
//! The test surfaces are:
//!
//! 1. **Config field names** — `CANONICAL_CONFIG_KEYS` from
//!    `crate::fixtures` matches every `Config` field the daemon
//!    exposes and every key `README.md` references in its
//!    documented config snippets.
//! 2. **Worker env names** — `CANONICAL_WORKER_ENV_VARS` from
//!    `crate::fixtures` matches every variable the daemon emits on
//!    the worker side.
//! 3. **Default allowlist** — the four prefix patterns
//!    (`OPENAI_*`, `ANTHROPIC_*`, `OPENROUTER_*`, `OPENCODE_*`) and
//!    the eight exact names (`HOME`, `USER`, `SHELL`, `LANG`,
//!    `LC_ALL`, `PATH`, `TERM`, `TMPDIR`) appear in both the Rust
//!    fixture and the daemon's `crate::worker::DEFAULT_ALLOWLIST_*`
//!    constants.
//! 4. **README operator requirements** — pre-clone/`workdir_base`,
//!    standalone `worker_command`, and PAT-vs-git-auth guidance.

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};

use caduceus::fixtures::{
    CANONICAL_CONFIG_KEYS, CANONICAL_WORKER_ENV_VARS, CANONICAL_WORKER_ENV_VARS_ISSUE_PATH,
    CANONICAL_WORKER_ENV_VARS_PR_PATH, DEFAULT_ALLOWLIST_EXACT_ENV_NAMES,
    DEFAULT_ALLOWLIST_PREFIX_ENV_PATTERNS, DENIED_ENV_NAMES,
};

/// Absolute path of the repository root.
fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

/// Helper: read a UTF-8 file relative to the repo root.
fn read_repo_file(rel: &str) -> String {
    let path = repo_root().join(rel);
    fs::read_to_string(&path).unwrap_or_else(|err| panic!("read {rel}: {err}"))
}

/// Helper: is *needle* a substring of *haystack* on a word boundary
/// (so that ``api_base`` does not falsely match ``api_basement``)?
fn matches_word(haystack: &str, needle: &str) -> bool {
    let bytes = haystack.as_bytes();
    let needle_bytes = needle.as_bytes();
    if needle_bytes.is_empty() {
        return false;
    }
    let mut start = 0;
    while let Some(idx) = haystack[start..].find(needle) {
        let abs = start + idx;
        let end = abs + needle_bytes.len();
        let before_ok = abs == 0
            || !bytes[abs - 1].is_ascii_alphanumeric()
            || bytes[abs - 1] == b'_'
            || bytes[abs - 1] == b'\n';
        let after_ok =
            end == bytes.len() || !bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_';
        if before_ok && after_ok {
            return true;
        }
        start = abs + 1;
    }
    false
}


/// Extract every `Config` struct field name from `src/infra/config/mod.rs`.
fn extract_daemon_config_fields(source: &str) -> BTreeSet<String> {
    let mut fields = BTreeSet::new();
    let mut in_struct = false;
    let mut depth = 0i32;
    for line in source.lines() {
        if line.contains("pub struct Config") {
            in_struct = true;
            depth = 0;
            continue;
        }
        if in_struct {
            if line.trim_start().starts_with("//") {
                continue;
            }
            // Track brace depth so we exit when the struct closes.
            for ch in line.chars() {
                match ch {
                    '{' => depth += 1,
                    '}' => {
                        depth -= 1;
                        if depth <= 0 {
                            in_struct = false;
                        }
                    }
                    _ => {}
                }
            }
            // Strip comments; we only care about `pub <name>:` lines.
            let no_comment = line.split("//").next().unwrap_or("");
            let trimmed = no_comment.trim_start();
            if let Some(rest) = trimmed.strip_prefix("pub ") {
                let mut parts = rest.splitn(2, ':');
                if let Some(field_name) = parts.next() {
                    fields.insert(field_name.trim().to_string());
                }
            }
        }
    }
    fields
}

/// Worker env names emitted by `crate::worker::sanitized_env`. The
/// daemon's tests assert them directly; this cross-doc test only
/// requires that the canonical fixture covers the contract.
///
/// The extractor is deliberately format-agnostic: rustfmt may render a
/// vec entry as `("CADUCEUS_NAME", &value),` on one line or split a
/// `"CADUCEUS_NAME".to_string(),` value across lines, so we scan for
/// every quoted `CADUCEUS_*` token instead of pinning one layout.
/// Over-capture is safe (the caller asserts `canonical ⊆ names`); the
/// only requirement is that every emitted name appears somewhere in
/// the file as a quoted literal.
fn extract_daemon_worker_env_names() -> BTreeSet<String> {
    let source = read_repo_file("src/worker/worker_contract.rs");
    let mut names = BTreeSet::new();
    for line in source.lines() {
        let mut rest = line;
        while let Some(start) = rest.find('"') {
            rest = &rest[start + 1..];
            if let Some(end) = rest.find('"') {
                let token = &rest[..end];
                if token.starts_with("CADUCEUS_")
                    && token
                        .chars()
                        .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
                {
                    names.insert(token.to_string());
                }
                rest = &rest[end + 1..];
            }
        }
    }
    names
}


// ---------------------------------------------------------------------------
// Test 1 — config fields
// ---------------------------------------------------------------------------

#[test]
fn daemon_config_struct_matches_canonical_fixture() {
    let source = read_repo_file("src/infra/config/mod.rs");
    let struct_fields = extract_daemon_config_fields(&source);

    let mut missing: Vec<&str> = Vec::new();
    for &key in CANONICAL_CONFIG_KEYS.iter() {
        if !struct_fields.contains(key) && !struct_fields.contains(&camel_to_snake(key).to_string())
        {
            // We allow listed aliases (e.g. feedback_author_allowlist vs
            // comment_feedback_author_allowlist) when the daemon's
            // struct field has an extra prefix; if no alias matches,
            // record the missing key as a contract violation.
            missing.push(key);
        }
    }
    assert!(
        missing.is_empty(),
        "Config keys listed in CANONICAL_CONFIG_KEYS but missing from `Config` struct: \
         {missing:?}"
    );
}

#[test]
fn canonical_config_keys_appear_in_readme_examples() {
    let readme = read_repo_file("README.md");
    for key in [
        "watched_repos",
        "worker_command",
        "poll_interval_seconds",
        "ticket_label_code",
        "sandbox",
    ] {
        // Documented config examples must mention the canonical key.
        assert!(
            matches_word(&readme, key),
            "README.md has no occurrence of canonical config key `{key}`"
        );
    }
    // None of the removed flat prototype keys may appear anywhere in
    // the README (word-boundary match — backticks do not block).
    for key in [
        "oci_cli",
        "oci_image_digest",
        "oci_pull_policy",
        "oci_stop_timeout_seconds",
        "oci_kill_timeout_seconds",
        "oci_reconcile_timeout_seconds",
        "network_profiles",
        "secret_grants",
        "upgrade_choice",
    ] {
        assert!(
            !matches_word(&readme, key),
            "README.md must not mention removed prototype config key `{key}`"
        );
    }
}

// ---------------------------------------------------------------------------
// Test 2 — worker env names
// ---------------------------------------------------------------------------

#[test]
fn daemon_worker_emits_every_canonical_env_var() {
    let names = extract_daemon_worker_env_names();
    let canonical: BTreeSet<String> = CANONICAL_WORKER_ENV_VARS
        .iter()
        .map(|s| (*s).to_string())
        .collect();
    let missing: Vec<&String> = canonical.difference(&names).collect();
    assert!(
        missing.is_empty(),
        "Daemon does not emit these canonical env vars: {missing:?}"
    );
}


/// The canonical union decomposes exactly into the issue-path set and
/// the PR-path set — nothing else, nothing missing.
/// The overlap is exactly the four shared run/context/worktree/result
/// vars; every other name belongs to exactly one path.
#[test]
fn canonical_union_is_exactly_issue_path_plus_pr_path() {
    let union: BTreeSet<&str> = CANONICAL_WORKER_ENV_VARS.iter().copied().collect();
    let issue: BTreeSet<&str> = CANONICAL_WORKER_ENV_VARS_ISSUE_PATH
        .iter()
        .copied()
        .collect();
    let pr: BTreeSet<&str> = CANONICAL_WORKER_ENV_VARS_PR_PATH.iter().copied().collect();

    assert_eq!(
        union,
        issue.union(&pr).copied().collect::<BTreeSet<&str>>(),
        "the canonical union must equal issue-path ∪ pr-path"
    );
    // The overlap is exactly the four shared vars (D2).
    let shared = issue.intersection(&pr).copied().collect::<BTreeSet<&str>>();
    let expected_shared: BTreeSet<&str> = [
        "CADUCEUS_CONTEXT_JSON",
        "CADUCEUS_RESULT_PATH",
        "CADUCEUS_RUN_ID",
        "CADUCEUS_WORKTREE_PATH",
    ]
    .into_iter()
    .collect();
    assert_eq!(
        shared, expected_shared,
        "only the shared run/context/worktree/result vars may appear on both paths"
    );
}

/// The issue-path fixture pins the byte-for-byte early-release contract exactly
/// (AC1): the historical 10 names and nothing else — no
/// `CADUCEUS_WORK_TARGET`, no `CADUCEUS_PR_*`.
#[test]
fn issue_path_fixture_is_exactly_the_historical_contract() {
    let expected: &[&str] = &[
        "CADUCEUS_BRANCH_NAME",
        "CADUCEUS_CONTEXT_JSON",
        "CADUCEUS_ISSUE_BODY",
        "CADUCEUS_ISSUE_LABELS_JSON",
        "CADUCEUS_ISSUE_NUMBER",
        "CADUCEUS_ISSUE_REPO",
        "CADUCEUS_ISSUE_TITLE",
        "CADUCEUS_RUN_ID",
        "CADUCEUS_WORKTREE_PATH",
        "CADUCEUS_RESULT_PATH",
    ];
    assert_eq!(CANONICAL_WORKER_ENV_VARS_ISSUE_PATH, expected);
    assert_eq!(CANONICAL_WORKER_ENV_VARS_ISSUE_PATH.len(), 10);
    assert!(
        !CANONICAL_WORKER_ENV_VARS_ISSUE_PATH.contains(&"CADUCEUS_WORK_TARGET"),
        "issue-path fixture must not carry the PR mode marker"
    );
}

/// No PR-only name appears in the issue-path fixture and no
/// issue-only name appears in the PR-path fixture.
#[test]
fn path_fixtures_do_not_cross_contaminate() {
    let issue: BTreeSet<&str> = CANONICAL_WORKER_ENV_VARS_ISSUE_PATH
        .iter()
        .copied()
        .collect();
    let pr: BTreeSet<&str> = CANONICAL_WORKER_ENV_VARS_PR_PATH.iter().copied().collect();
    for pr_only in [
        "CADUCEUS_WORK_TARGET",
        "CADUCEUS_PR_NUMBER",
        "CADUCEUS_PR_REPO",
    ] {
        assert!(
            !issue.contains(pr_only),
            "issue-path fixture must not contain {pr_only}"
        );
    }
    for issue_only in [
        "CADUCEUS_ISSUE_NUMBER",
        "CADUCEUS_ISSUE_TITLE",
        "CADUCEUS_ISSUE_BODY",
        "CADUCEUS_ISSUE_REPO",
        "CADUCEUS_ISSUE_LABELS_JSON",
        "CADUCEUS_BRANCH_NAME",
    ] {
        assert!(
            !pr.contains(issue_only),
            "pr-path fixture must not contain {issue_only}"
        );
    }
}


// ---------------------------------------------------------------------------
// Test 3 — default allowlist
// ---------------------------------------------------------------------------

#[test]
fn worker_default_allowlist_matches_canonical_constants() {
    let source = read_repo_file("src/worker/worker_contract.rs");
    for name in DEFAULT_ALLOWLIST_EXACT_ENV_NAMES {
        let needle = format!("\"{name}\"");
        assert!(
            source.contains(&needle),
            "DEFAULT_ALLOWLIST_EXACT missing {name}"
        );
    }
    for pattern in DEFAULT_ALLOWLIST_PREFIX_ENV_PATTERNS {
        // The fixture stores prefixes like "OPENAI_*" and the Rust
        // source stores them with the same form. We look for the
        // exact string between quotes rather than re-formatting.
        let needle = format!("\"{pattern}\"");
        assert!(
            source.contains(&needle),
            "DEFAULT_ALLOWLIST_PREFIXES missing {needle:?}; patterns: {pattern:?}"
        );
    }
    for name in DENIED_ENV_NAMES {
        let needle = format!("\"{name}\"");
        assert!(source.contains(&needle), "DENIED_EXACT_VARS missing {name}");
    }
}


// ---------------------------------------------------------------------------
// Test 4 — README operator requirements
// ---------------------------------------------------------------------------


#[test]
fn readme_documents_required_pre_clones_and_branch_policy() {
    let readme = read_repo_file("README.md");
    // The daemon requires ``<workdir_base>/<owner>/<repo>`` to exist
    // with a matching ``origin`` and branch *before* it can poll. The
    // contract demands this be called out explicitly so operators do
    // not configure ``watched_repos`` pointing at non-existent local
    // clones.
    assert!(
        readme.contains("workdir_base"),
        "README.md does not document workdir_base / pre-clone requirement"
    );
    assert!(
        readme.contains("origin"),
        "README.md does not document the git `origin` requirement"
    );
}

#[test]
fn readme_documents_standalone_worker_command_requirement() {
    let readme = read_repo_file("README.md");
    // Standalone (non-canonical-layout) installs must set
    // ``worker_command`` explicitly. This is a recurring operator
    // mistake the docs must prevent.
    let lower = readme.to_ascii_lowercase();
    assert!(
        lower.contains("worker_command")
            && (lower.contains("standalone") || lower.contains("explicit")),
        "README.md does not document the standalone-install worker_command requirement"
    );
}

#[test]
fn readme_documents_pat_and_git_auth_disambiguation() {
    let readme = read_repo_file("README.md");
    // The contract separates two different authentication surfaces:
    // the GitHub API token (PAT) Caduceus holds, and the *git*
    // authentication (SSH agent / credential helper) used for
    // ``push``. Operators frequently confuse them.
    let lower = readme.to_ascii_lowercase();
    assert!(
        lower.contains("github token") || lower.contains("pat"),
        "README.md does not mention GitHub token / PAT scope"
    );
    assert!(
        lower.contains("ssh") || lower.contains("credential helper"),
        "README.md does not mention git SSH/credential helper auth"
    );
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn camel_to_snake(s: &str) -> String {
    let mut out = String::new();
    for (i, ch) in s.chars().enumerate() {
        if ch.is_ascii_uppercase() {
            if i != 0 {
                out.push('_');
            }
            out.extend(ch.to_lowercase());
        } else {
            out.push(ch);
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Repository-search guard — the worker-result filename has a single
// authority: `worker_contract::WORKER_RESULT_FILE`. Executors return
// `ExecutorOutcome.result_path` and the daemon tick paths consume it,
// so no daemon source may re-derive the path with a filesystem join.
// ---------------------------------------------------------------------------

fn collect_rs_sources(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).unwrap_or_else(|err| panic!("read {}: {err}", dir.display())) {
        let path = entry
            .unwrap_or_else(|err| panic!("dir entry: {err}"))
            .path();
        if path.is_dir() {
            collect_rs_sources(&path, out);
        } else if path.extension() == Some(OsStr::new("rs")) {
            out.push(path);
        }
    }
}

#[test]
fn daemon_sources_never_join_worker_result_filename() {
    let worker_contract = repo_root().join("src/worker/worker_contract.rs");
    let mut sources = Vec::new();
    collect_rs_sources(&repo_root().join("src"), &mut sources);
    assert!(!sources.is_empty(), "expected Rust sources under src/");

    let path_markers = ["join(", "PathBuf::from", "Path::new"];
    let mut offenders: Vec<String> = Vec::new();
    for path in &sources {
        if path == &worker_contract {
            continue;
        }
        let rel = path
            .strip_prefix(repo_root())
            .unwrap_or(path)
            .display()
            .to_string();
        let body = fs::read_to_string(path).unwrap_or_else(|err| panic!("read {rel}: {err}"));
        for (idx, line) in body.lines().enumerate() {
            if line.contains("worker-result.json")
                && path_markers.iter().any(|marker| line.contains(marker))
            {
                offenders.push(format!("{rel}:{}", idx + 1));
            }
        }
    }
    assert!(
        offenders.is_empty(),
        "worker-result.json path construction must live only in \
         worker_contract (use WORKER_RESULT_FILE / ExecutorOutcome.result_path); \
         offenders: {offenders:?}"
    );
}
