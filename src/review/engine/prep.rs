//! Prep bundle: the daemon-side, bounded view of a PR shared by
//! the LLM finder and the static lane. `build_prep` reads the
//! mirror at the pinned target, drops files that must never reach
//! a prompt into a skip manifest with a reason, and parses added
//! lines for the static lane. Text stays raw; scrubbing is at egress.

use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use super::static_analysis::is_test_path;
use crate::infra::error::{CaduceusError, CaduceusResult};
use crate::repo::mirror::{
    BareMirror, DiffListingDegradation, DiffName, MAX_DIFF_BATCH_ARG_BYTES, MAX_DIFF_BATCH_BYTES,
    MAX_DIFF_BATCH_PATHS, MAX_DIFF_NAMES_BYTES,
};
use crate::review::{find_ascii_case_insensitive, Category, ReviewResult, ReviewTarget, Severity};
use crate::worktree::GitRunner;

/// Per-file diff ceiling; a larger diff is skipped whole.
pub const MAX_DIFF_BYTES_PER_FILE: usize = 256 * 1024;
pub const MAX_CHANGED_FILES: usize = 300;
pub const MAX_PRIOR_FINDINGS: usize = 100;
/// Raw changed-file names enumerated per prep. Names beyond
/// this become `too_many_files` entries without loading diffs.
pub const MAX_RAW_CHANGED_FILES: usize = 1000;
/// Cumulative diff bytes per prep; files beyond are skipped unloaded.
pub const MAX_TOTAL_DIFF_BYTES: usize = 64 * 1024 * 1024;
/// Snapshot version of `PrepBundle`: a bundle must replay
/// identically without a live mirror or GitHub. `SkippedFile.bytes`
/// is `Option<usize>` (unknown size is `None`, never a misstating
/// 0). The worker envelope boundary rejects any other version.
pub const PREP_BUNDLE_SCHEMA_VERSION: u32 = 1;
/// Byte cap for the rendered skip manifest, which rides in
/// every prompt round and must not blow the prompt budget.
pub const MAX_SKIP_MANIFEST_BYTES: usize = 8 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SkipReason {
    OversizedDiff,
    Lockfile,
    Generated,
    Vendor,
    SecretFile,
    Binary,
    TooManyFiles,
    UnknownStatus,
}

impl SkipReason {
    pub fn as_str(self) -> &'static str {
        match self {
            SkipReason::OversizedDiff => "oversized_diff",
            SkipReason::Lockfile => "lockfile",
            SkipReason::Generated => "generated",
            SkipReason::Vendor => "vendor",
            SkipReason::SecretFile => "secret_file",
            SkipReason::Binary => "binary",
            SkipReason::TooManyFiles => "too_many_files",
            SkipReason::UnknownStatus => "unknown_status",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SkippedFile {
    pub path: String,
    pub reason: SkipReason,
    /// Diff bytes where the skip reason measured them (content
    /// skips); `None` when the size was never known (path-only
    /// skips) — never a misstating 0. Legacy wire
    /// numbers decode as `Some(n)`.
    pub bytes: Option<usize>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AddedLine {
    pub line: u32,
    pub text: String,
}

/// One included changed file: raw diff plus parsed added lines.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ChangedFile {
    pub path: String,
    pub orig_path: Option<String>,
    pub status: char,
    pub diff: String,
    pub added_lines: Vec<AddedLine>,
}

/// Prior finding echoed as prompt context to avoid re-reporting.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PriorFinding {
    pub id: String,
    pub severity: Severity,
    pub category: Category,
    pub title: String,
    pub path: Option<String>,
    pub line: Option<u32>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PrepBundle {
    pub schema_version: u32,
    pub target: ReviewTarget,
    pub pr_title: String,
    pub pr_body: String,
    pub discussion: String,
    pub changed_files: Vec<ChangedFile>,
    pub skipped_files: Vec<SkippedFile>,
    pub prior_findings: Vec<PriorFinding>,
}

impl PrepBundle {
    /// One-line-per-file skip manifest. Deterministic: prep order
    /// is git's path-sorted diff order.
    pub fn skip_manifest(&self) -> String {
        let mut out = String::new();
        let mut omitted = 0usize;
        for skipped in &self.skipped_files {
            let line = format!(
                "- {} ({})\n",
                manifest_display_path(&skipped.path),
                skipped.reason.as_str()
            );
            if out.len() + line.len() > MAX_SKIP_MANIFEST_BYTES {
                omitted += 1;
                continue;
            }
            out.push_str(&line);
        }
        if omitted > 0 {
            out.push_str(&format!("... {omitted} more skipped file(s) omitted\n"));
        }
        out.trim_end().to_string()
    }

    /// Canonical `ChangedFile.path` for a tool lookup.
    ///
    /// An exact `path` match wins across the whole change set, so a
    /// rename `orig_path` cannot steal credit from a live file that
    /// now occupies that name (swap, or rename plus recreate).
    /// `orig_path` aliases only for status `'R'`: a copy leaves the
    /// source unchanged, and reading it must not credit the copy.
    pub fn canonical_changed_path(&self, path: &str) -> Option<&str> {
        if let Some(file) = self.changed_files.iter().find(|file| file.path == path) {
            return Some(file.path.as_str());
        }
        self.changed_files.iter().find_map(|file| {
            if file.status == 'R' && file.orig_path.as_deref() == Some(path) {
                Some(file.path.as_str())
            } else {
                None
            }
        })
    }

    /// Reviewable churn: added plus deleted lines across included
    /// files. Skipped, deleted, and mode-only files contribute 0.
    pub fn reviewable_churn(&self) -> usize {
        self.changed_files.iter().map(file_churn).sum()
    }
}

/// Added plus deleted lines in one included file's hunks (0 if no diff).
fn file_churn(file: &ChangedFile) -> usize {
    file.added_lines.len() + count_deleted_lines(&file.diff)
}

// Sampling class: production (0) before tests (1) before docs (2).
fn path_priority_class(path: &str) -> u8 {
    if is_test_path(path) {
        return 1;
    }
    let lower = path.to_lowercase();
    if lower
        .split('/')
        .any(|component| matches!(component, "docs" | "doc" | "documentation"))
    {
        return 2;
    }
    let base = lower.rsplit('/').next().unwrap_or(&lower);
    if base.ends_with(".md") || base.ends_with(".rst") || base.ends_with(".adoc") {
        return 2;
    }
    0
}

/// Deterministic priority order: hunk-bearing files first, churn
/// descending, production before tests before docs at equal churn,
/// name-only files last, path ascending as tie-break. Drops nothing.
pub fn sort_changed_files_by_priority(files: &mut [ChangedFile]) {
    files.sort_by(|a, b| {
        let tier = |f: &ChangedFile| if f.diff.is_empty() { 1 } else { 0 };
        tier(a)
            .cmp(&tier(b))
            .then_with(|| file_churn(b).cmp(&file_churn(a)))
            .then_with(|| path_priority_class(&a.path).cmp(&path_priority_class(&b.path)))
            .then_with(|| a.path.cmp(&b.path))
    });
}

// Path text safe for summary/sticky: neutralise control chars,
// backticks, and HTML/marker sequences a crafted filename could inject.
fn manifest_display_path(path: &str) -> String {
    let mut cleaned: String = path
        .chars()
        .map(|c| if c.is_control() || c == '`' { '?' } else { c })
        .collect();
    // Break marker/HTML needles, incl. whitespace/slash variants.
    for needle in [
        "<!-- caduceus-auto-review",
        "</details>",
        "</details >",
        "</details/>",
        "<details>",
        "<details/>",
        "<details ",
        "</summary>",
        "</summary >",
        "<summary>",
        "<summary ",
    ] {
        let mut rebuilt = String::with_capacity(cleaned.len());
        let mut rest = cleaned.as_str();
        while let Some(pos) = find_ascii_case_insensitive(rest, needle) {
            rebuilt.push_str(&rest[..pos]);
            rebuilt.push_str(&format!("<\u{200b}{}", &needle[1..]));
            rest = &rest[pos + needle.len()..];
        }
        rebuilt.push_str(rest);
        cleaned = rebuilt;
    }
    // Filenames can carry credential-shaped text; the manifest is a publication surface.
    super::static_analysis::redact_all_credential_patterns(&cleaned)
}

fn basename(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// Credential-bearing paths: never diffed or tool-readable; shared deny set.
/// `.env.example` / `.env.sample` / `.env.template` stay allowed placeholders.
pub fn is_secret_path(path: &str) -> bool {
    let normalized = path.replace('\\', "/");
    let lower_path = normalized.to_lowercase();
    let base = basename(&lower_path);

    // Case-insensitive `.env*` prefix and `*.env` suffix, fail-closed:
    // `.ENV`, `.env.local`, `prod.env`, `app.env` all deny; documented
    // placeholder names (any case) stay readable.
    if (base.starts_with(".env") || base.ends_with(".env"))
        && !matches!(base, ".env.example" | ".env.sample" | ".env.template")
    {
        return true;
    }

    if matches!(
        base,
        "id_rsa"
            | "id_ed25519"
            | "id_ecdsa"
            | "id_dsa"
            | ".netrc"
            | ".git-credentials"
            | ".npmrc"
            | ".pypirc"
            | "secrets.yaml"
            | "secrets.yml"
            | "secrets.json"
            | "secrets.toml"
            | "secret.json"
            | "credentials"
            | "terraform.tfstate"
    ) {
        return true;
    }

    if base.ends_with(".pem")
        || base.ends_with(".key")
        || base.ends_with(".p12")
        || base.ends_with(".pfx")
        || base.ends_with(".jks")
        || base.ends_with(".kdbx")
        || base.ends_with(".ppk")
        || base.ends_with(".ovpn")
        || base.ends_with(".keystore")
        || base.ends_with(".tfstate")
        || base.ends_with(".tfstate.backup")
        || base.ends_with(".tfvars")
    {
        return true;
    }

    if base.ends_with(".json")
        && (base.starts_with("service-account") || base.contains("credentials"))
    {
        return true;
    }

    if lower_path == ".aws/credentials"
        || lower_path.ends_with("/.aws/credentials")
        || lower_path == ".kube/config"
        || lower_path.ends_with("/.kube/config")
        || lower_path == ".docker/config.json"
        || lower_path.ends_with("/.docker/config.json")
    {
        return true;
    }

    lower_path.split('/').any(|component| component == ".gnupg")
}

const LOCKFILE_BASENAMES: &[&str] = &[
    "Cargo.lock",
    "package-lock.json",
    "yarn.lock",
    "pnpm-lock.yaml",
    "poetry.lock",
    "Pipfile.lock",
    "Gemfile.lock",
    "composer.lock",
    "flake.lock",
    "go.sum",
];

/// Path-only classification. Secret files win first so a `.env`
/// inside `vendor/` still reports as a secret.
pub fn classify_path_skip(path: &str) -> Option<SkipReason> {
    if is_secret_path(path) {
        return Some(SkipReason::SecretFile);
    }
    // Seed-corpus fixture payloads are excluded so lane budget
    // lands on the generator + pins; payloads stay tool-readable
    // and their churn stays out of bucket sizing.
    if path.starts_with("tests/eval/fixtures/seed-corpus/") {
        return Some(SkipReason::Generated);
    }
    let base = basename(path);
    if LOCKFILE_BASENAMES.contains(&base) || base.ends_with(".lock") {
        return Some(SkipReason::Lockfile);
    }
    if path
        .split('/')
        .any(|component| matches!(component, "vendor" | "node_modules" | "target"))
    {
        return Some(SkipReason::Vendor);
    }
    if base.ends_with(".min.js") || base.ends_with(".min.css") || base.ends_with(".map") {
        return Some(SkipReason::Generated);
    }
    None
}

/// Added lines scanned for the generated marker: generated files
/// carry it at the top; a marker deep in a hand-written file is
/// just a comment about codegen and must not skip the file.
const MAX_GENERATED_MARKER_ADDED_LINES: usize = 5;

// Content-based generated check: standard marker in the diff head.
fn has_generated_marker(diff: &str) -> bool {
    // Added lines only: removing a marker must not skip the file.
    diff.lines()
        .filter(|line| line.starts_with('+') && !line.starts_with("+++"))
        .take(MAX_GENERATED_MARKER_ADDED_LINES)
        .any(|line| line.contains("Code generated") && line.contains("DO NOT EDIT"))
}

fn is_binary_diff(diff: &str) -> bool {
    diff.lines()
        .take(4)
        .any(|line| line.starts_with("Binary files ") && line.ends_with(" differ"))
}

/// Parse added lines (new-side numbers) from a unified diff.
/// A blank line inside a hunk is a context line.
pub fn parse_added_lines(diff: &str) -> Vec<AddedLine> {
    let mut added = Vec::new();
    let mut new_line: Option<u32> = None;
    for line in diff.lines() {
        if line.starts_with("diff --git ") {
            new_line = None;
            continue;
        }
        if let Some(rest) = line.strip_prefix("@@ ") {
            new_line = rest
                .split(' ')
                .find(|token| token.starts_with('+'))
                .and_then(|token| token[1..].split(',').next())
                .and_then(|start| start.parse::<u32>().ok());
            continue;
        }
        // Inside a hunk every line is addition/deletion/context;
        // `---`/`+++` headers only occur before the first `@@`.
        let Some(current) = new_line else {
            continue;
        };
        if let Some(text) = line.strip_prefix('+') {
            added.push(AddedLine {
                line: current,
                text: text.to_string(),
            });
            new_line = Some(current + 1);
        } else if line.starts_with('-') {
            // Deletion consumes an old-side line only.
        } else if line.starts_with('\\') {
            // "\ No newline at end of file" — no line consumed.
        } else {
            // Context line (including a bare empty line).
            new_line = Some(current + 1);
        }
    }
    added
}

/// Count deleted lines inside hunks (counterpart of
/// [`parse_added_lines`]). Headers before the first `@@` never count.
pub fn count_deleted_lines(diff: &str) -> usize {
    let mut deleted = 0;
    let mut in_hunk = false;
    for line in diff.lines() {
        if line.starts_with("diff --git ") {
            in_hunk = false;
            continue;
        }
        if line.starts_with("@@ ") {
            in_hunk = true;
            continue;
        }
        if in_hunk && line.starts_with('-') {
            deleted += 1;
        }
    }
    deleted
}

/// Inclusive new-file line spans covered by a changed file's diff hunks
/// (plus any explicitly recorded `added_lines`). Pure-deletion hunks
/// (`+N,0`) contribute their anchor line `N.max(1)`.
pub fn diff_line_ranges(file: &ChangedFile) -> Vec<(u32, u32)> {
    let mut ranges: Vec<(u32, u32)> = Vec::new();
    for line in file.diff.lines() {
        if !line.starts_with("@@ ") {
            continue;
        }
        let Some(after_plus) = line.split_once('+').map(|(_, rest)| rest) else {
            continue;
        };
        let spec = after_plus
            .split(|c: char| c.is_whitespace())
            .next()
            .unwrap_or("");
        let (start_str, count_str) = match spec.split_once(',') {
            Some((s, c)) => (s, Some(c)),
            None => (spec, None),
        };
        let Ok(start) = start_str.parse::<u32>() else {
            continue;
        };
        let count = match count_str {
            Some(c) => match c.parse::<u32>() {
                Ok(n) => n,
                Err(_) => continue,
            },
            None => 1,
        };
        if count == 0 {
            let anchor = start.max(1);
            ranges.push((anchor, anchor));
        } else {
            let lo = start.max(1);
            let hi = lo.saturating_add(count - 1);
            ranges.push((lo, hi));
        }
    }
    for added in &file.added_lines {
        ranges.push((added.line, added.line));
    }
    ranges
}

/// Caller-supplied prep inputs beyond the pinned target: PR text
/// (fetched by the caller) and the cancellation token. Load
/// discipline: enumerate names first, never load a diff for
/// path-classified files, and check `cancel` between files.
#[derive(Debug)]
pub struct PrepInputs<'a> {
    pub pr_title: &'a str,
    pub pr_body: &'a str,
    pub discussion: &'a str,
    pub prior_findings: Vec<PriorFinding>,
    pub cancel: Option<&'a CancellationToken>,
    pub max_changed_files: usize,
}

/// Prep timing sidecar from one `build_prep_timed` call.
/// Deliberately not a `PrepBundle` field: monotonic timings
/// would poison deterministic bundle replay/equality.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct PrepTimings {
    /// Whole `build_prep` call, entry to `Ok` return.
    pub prep_ms: u64,
    /// Around the changed-name listing call only.
    pub prep_listing_ms: u64,
    /// Batched diff fetch awaits plus in-loop
    /// classification/parsing. Invariant: listing + fetch <= prep_ms.
    pub prep_fetch_ms: u64,
}

fn elapsed_ms(start: std::time::Instant) -> u64 {
    u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX)
}

pub async fn build_prep(
    mirror: &BareMirror,
    runner: &GitRunner,
    target: &ReviewTarget,
    inputs: PrepInputs<'_>,
) -> CaduceusResult<PrepBundle> {
    let (bundle, _timings) = build_prep_timed(mirror, runner, target, inputs).await?;
    Ok(bundle)
}

/// [`build_prep`] plus its [`PrepTimings`] sidecar. Early errors
/// produce no bundle — timings are discarded with the error.
pub async fn build_prep_timed(
    mirror: &BareMirror,
    runner: &GitRunner,
    target: &ReviewTarget,
    inputs: PrepInputs<'_>,
) -> CaduceusResult<(PrepBundle, PrepTimings)> {
    build_prep_inner(
        mirror,
        runner,
        target,
        inputs,
        MAX_DIFF_NAMES_BYTES,
        MAX_DIFF_BATCH_BYTES,
        None,
    )
    .await
}

/// [`build_prep`] against an explicit diff-names byte cap:
/// the seam that lets tests drive the truncated-listing
/// degraded path without generating a >16 MiB listing.
/// Production callers use [`build_prep`] (const cap).
#[doc(hidden)]
pub async fn build_prep_with_diff_names_cap(
    mirror: &BareMirror,
    runner: &GitRunner,
    target: &ReviewTarget,
    inputs: PrepInputs<'_>,
    diff_names_cap_bytes: usize,
) -> CaduceusResult<PrepBundle> {
    let (bundle, _timings) = build_prep_inner(
        mirror,
        runner,
        target,
        inputs,
        diff_names_cap_bytes,
        MAX_DIFF_BATCH_BYTES,
        None,
    )
    .await?;
    Ok(bundle)
}

/// [`build_prep`] against an explicit per-spawn diff batch byte
/// cap: the seam that lets tests drive the batch-bisection and
/// fallback paths without generating >16 MiB diffs. Production
/// callers use [`build_prep`] (const cap).
#[doc(hidden)]
pub async fn build_prep_with_diff_batch_cap(
    mirror: &BareMirror,
    runner: &GitRunner,
    target: &ReviewTarget,
    inputs: PrepInputs<'_>,
    diff_batch_cap_bytes: usize,
) -> CaduceusResult<PrepBundle> {
    let (bundle, _timings) = build_prep_inner(
        mirror,
        runner,
        target,
        inputs,
        MAX_DIFF_NAMES_BYTES,
        diff_batch_cap_bytes,
        None,
    )
    .await?;
    Ok(bundle)
}

/// [`build_prep`] from a pre-parsed diff-names listing: the seam
/// that lets tests drive degradation causes real git cannot emit
/// (an unknown status letter) at the manifest level.
/// Production callers use [`build_prep`].
#[doc(hidden)]
pub async fn build_prep_with_diff_names(
    mirror: &BareMirror,
    runner: &GitRunner,
    target: &ReviewTarget,
    inputs: PrepInputs<'_>,
    names: Vec<DiffName>,
    degradation: DiffListingDegradation,
) -> CaduceusResult<PrepBundle> {
    let (bundle, _timings) = build_prep_inner(
        mirror,
        runner,
        target,
        inputs,
        MAX_DIFF_NAMES_BYTES,
        MAX_DIFF_BATCH_BYTES,
        Some((names, degradation)),
    )
    .await?;
    Ok(bundle)
}

async fn build_prep_inner(
    mirror: &BareMirror,
    runner: &GitRunner,
    target: &ReviewTarget,
    inputs: PrepInputs<'_>,
    diff_names_cap_bytes: usize,
    diff_batch_cap_bytes: usize,
    names_override: Option<(Vec<DiffName>, DiffListingDegradation)>,
) -> CaduceusResult<(PrepBundle, PrepTimings)> {
    let prep_start = std::time::Instant::now();
    let PrepInputs {
        pr_title,
        pr_body,
        discussion,
        prior_findings,
        cancel,
        max_changed_files,
    } = inputs;
    let listing_start = std::time::Instant::now();
    let (names, degradation) = match names_override {
        Some(pair) => pair,
        None => {
            mirror
                .diff_names_with_truncation_capped(
                    runner,
                    &target.merge_base,
                    &target.head_sha,
                    diff_names_cap_bytes,
                )
                .await?
        }
    };
    let prep_listing_ms = elapsed_ms(listing_start);
    let fetch_start = std::time::Instant::now();
    let mut changed_files: Vec<ChangedFile> = Vec::new();
    let mut skipped_files: Vec<SkippedFile> = Vec::new();
    let mut total_diff_bytes: usize = 0;
    // Slot accounting: deleted entries are name-only
    // includes that never consume slots, so a flood of deletions
    // cannot squeeze out included files enumerated after them.
    // Every non-deleted inclusion counts toward the bound —
    // ordinary and mode-only alike — so chmod-only floods are
    // bounded too.
    let mut included_count: usize = 0;
    enum WaveItem {
        Skipped(SkippedFile),
        Deleted(DiffName),
        Fetch { name: DiffName, fetch_idx: usize },
    }
    let mut names_iter = names.into_iter().enumerate().peekable();
    while names_iter.peek().is_some() {
        if cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err(CaduceusError::Cancelled);
        }
        let remaining_slots = max_changed_files.saturating_sub(included_count);
        let wave_max_paths = remaining_slots.min(MAX_DIFF_BATCH_PATHS);
        let mut wave: Vec<WaveItem> = Vec::new();
        let mut fetch_paths: Vec<String> = Vec::new();
        let mut fetch_arg_bytes: usize = 0;
        while let Some((_, peeked_name)) = names_iter.peek() {
            if cancel.is_some_and(CancellationToken::is_cancelled) {
                return Err(CaduceusError::Cancelled);
            }
            if !fetch_paths.is_empty()
                && (fetch_paths.len() >= wave_max_paths
                    || fetch_arg_bytes.saturating_add(peeked_name.path.len().saturating_add(16))
                        > MAX_DIFF_BATCH_ARG_BYTES)
            {
                break;
            }
            let (index, name) = names_iter.next().expect("peeked above");
            if index >= MAX_RAW_CHANGED_FILES {
                wave.push(WaveItem::Skipped(SkippedFile {
                    path: name.path,
                    reason: SkipReason::TooManyFiles,
                    bytes: None,
                }));
                continue;
            }
            // Path-only reasons first (incl. rename-from, so a renamed
            // `.env` cannot leak its diff under a clean name).
            if name.orig_path.as_deref().is_some_and(is_secret_path) {
                wave.push(WaveItem::Skipped(SkippedFile {
                    path: name.path,
                    reason: SkipReason::SecretFile,
                    bytes: None,
                }));
                continue;
            }
            // Rename-from-lockfile/vendor: the orig path
            // is classified too, or a renamed lockfile/vendor file
            // leaks its diff under a clean name (the secret-origin
            // check above is the secret-origin special case of the same rule).
            if let Some(reason) = name.orig_path.as_deref().and_then(classify_path_skip) {
                wave.push(WaveItem::Skipped(SkippedFile {
                    path: name.path,
                    reason,
                    bytes: None,
                }));
                continue;
            }
            if let Some(reason) = classify_path_skip(&name.path) {
                wave.push(WaveItem::Skipped(SkippedFile {
                    path: name.path,
                    reason,
                    bytes: None,
                }));
                continue;
            }
            if name.status == 'D' {
                // Deleted files carry no diff text; the finder needs
                // the name, never the removed body.
                wave.push(WaveItem::Deleted(name));
                continue;
            }
            // Slot cap before any diff fetch: past
            // `max_changed_files` non-deleted inclusions, entries are
            // skipped unloaded instead of spawning a diff fetch whose
            // result would be discarded. Deleted entries above are
            // exempt (name-only, slot-free).
            if included_count >= max_changed_files {
                wave.push(WaveItem::Skipped(SkippedFile {
                    path: name.path,
                    reason: SkipReason::TooManyFiles,
                    bytes: None,
                }));
                continue;
            }
            if total_diff_bytes >= MAX_TOTAL_DIFF_BYTES {
                wave.push(WaveItem::Skipped(SkippedFile {
                    path: name.path,
                    reason: SkipReason::OversizedDiff,
                    bytes: None,
                }));
                continue;
            }
            let fetch_idx = fetch_paths.len();
            fetch_arg_bytes = fetch_arg_bytes.saturating_add(name.path.len().saturating_add(16));
            fetch_paths.push(name.path.clone());
            wave.push(WaveItem::Fetch { name, fetch_idx });
            if fetch_paths.len() >= wave_max_paths || fetch_arg_bytes >= MAX_DIFF_BATCH_ARG_BYTES {
                break;
            }
        }
        let mut batch_diffs: Vec<Vec<u8>> = Vec::new();
        if !fetch_paths.is_empty() {
            let fetch_refs: Vec<&str> = fetch_paths.iter().map(|s| s.as_str()).collect();
            let remaining_budget = MAX_TOTAL_DIFF_BYTES.saturating_sub(total_diff_bytes);
            batch_diffs = mirror
                .diff_files_batch_capped(
                    runner,
                    &target.merge_base,
                    &target.head_sha,
                    &fetch_refs,
                    diff_batch_cap_bytes,
                    Some(remaining_budget),
                    cancel,
                )
                .await?;
        }
        for item in wave {
            if cancel.is_some_and(CancellationToken::is_cancelled) {
                return Err(CaduceusError::Cancelled);
            }
            match item {
                WaveItem::Skipped(skipped) => skipped_files.push(skipped),
                WaveItem::Deleted(name) => {
                    changed_files.push(ChangedFile {
                        path: name.path,
                        orig_path: name.orig_path,
                        status: name.status,
                        diff: String::new(),
                        added_lines: Vec::new(),
                    });
                }
                WaveItem::Fetch { name, fetch_idx } => {
                    if included_count >= max_changed_files {
                        skipped_files.push(SkippedFile {
                            path: name.path,
                            reason: SkipReason::TooManyFiles,
                            bytes: None,
                        });
                        continue;
                    }
                    if total_diff_bytes >= MAX_TOTAL_DIFF_BYTES {
                        skipped_files.push(SkippedFile {
                            path: name.path,
                            reason: SkipReason::OversizedDiff,
                            bytes: None,
                        });
                        continue;
                    }
                    let diff_bytes = std::mem::take(&mut batch_diffs[fetch_idx]);
                    let bytes = diff_bytes.len();
                    total_diff_bytes = total_diff_bytes.saturating_add(bytes);
                    let diff = String::from_utf8_lossy(&diff_bytes).into_owned();
                    // Path classes already applied; then binary, generated
                    // marker, then size — so each skip reports its real reason.
                    let content_skip = if is_binary_diff(&diff) {
                        Some(SkipReason::Binary)
                    } else if has_generated_marker(&diff) {
                        Some(SkipReason::Generated)
                    } else if bytes > MAX_DIFF_BYTES_PER_FILE {
                        Some(SkipReason::OversizedDiff)
                    } else {
                        None
                    };
                    match content_skip {
                        Some(reason) => skipped_files.push(SkippedFile {
                            path: name.path,
                            reason,
                            bytes: Some(bytes),
                        }),
                        None => {
                            // Mode-only changes carry no diff text either.
                            let mode_only = !diff.contains("\n@@ ")
                                && (diff.contains("old mode") || diff.contains("new mode"));
                            let (diff, added_lines) = if mode_only {
                                (String::new(), Vec::new())
                            } else {
                                let added_lines = parse_added_lines(&diff);
                                (diff, added_lines)
                            };
                            included_count += 1;
                            changed_files.push(ChangedFile {
                                path: name.path,
                                orig_path: name.orig_path,
                                status: name.status,
                                diff,
                                added_lines,
                            });
                        }
                    }
                }
            }
        }
    }
    // Degraded listings record the actual cause in the manifest
    // instead of failing the whole run: the tail of the PR is
    // unknown either way, but the reason must not misstate which
    // bound was hit.
    match degradation {
        DiffListingDegradation::TruncatedAtByteCap => {
            skipped_files.push(SkippedFile {
                path: "(changed-file listing truncated at byte cap)".to_string(),
                reason: SkipReason::TooManyFiles,
                bytes: None,
            });
        }
        DiffListingDegradation::UnknownStatus => {
            skipped_files.push(SkippedFile {
                path: "(changed-file listing stopped at unknown status)".to_string(),
                reason: SkipReason::UnknownStatus,
                bytes: None,
            });
        }
        DiffListingDegradation::None => {}
    }
    let prep_fetch_ms = elapsed_ms(fetch_start);
    sort_changed_files_by_priority(&mut changed_files);
    let bundle = PrepBundle {
        schema_version: PREP_BUNDLE_SCHEMA_VERSION,
        target: target.clone(),
        pr_title: pr_title.to_string(),
        pr_body: pr_body.to_string(),
        discussion: discussion.to_string(),
        changed_files,
        skipped_files,
        prior_findings,
    };
    let timings = PrepTimings {
        prep_ms: elapsed_ms(prep_start),
        prep_listing_ms,
        prep_fetch_ms,
    };
    Ok((bundle, timings))
}

/// Project a prior `ReviewResult` into prompt-context findings,
/// capped, with titles truncated and extended-redacted at
/// projection (migrated titles may predate the current redaction set).
pub fn prior_findings_from(result: &ReviewResult) -> Vec<PriorFinding> {
    let Some(review) = &result.review else {
        return Vec::new();
    };
    review
        .findings
        .iter()
        .take(MAX_PRIOR_FINDINGS)
        .map(|finding| PriorFinding {
            id: finding.id.clone(),
            severity: finding.severity,
            category: finding.category,
            title: super::static_analysis::redact_all_credential_patterns(&finding.title)
                .chars()
                .take(160)
                .collect(),
            path: finding
                .path
                .as_ref()
                .map(|p| super::static_analysis::redact_all_credential_patterns(p)),
            line: finding.line,
        })
        .collect()
}
