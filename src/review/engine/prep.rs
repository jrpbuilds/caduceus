//! Phase 1 prep bundle (spec §1.1): the daemon-side, bounded view
//! of a PR that both the LLM finder and the deterministic static
//! lane consume.
//!
//! `build_prep` reads the mirror at the pinned target
//! (`merge_base`..`head_sha` as two endpoints), drops files that
//! must never reach a prompt (secret files, lockfiles, generated
//! code, vendored trees, binaries, oversized diffs) into a skip
//! manifest with a reason, and parses added lines with new-side
//! numbers for the static lane. Text stays raw here; the prompt
//! builder applies fence-escaping and secret scrubbing at egress.

use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use super::static_analysis::is_test_path;
use crate::infra::error::{CaduceusError, CaduceusResult};
use crate::repo::mirror::BareMirror;
use crate::review::{Category, ReviewResultV3, ReviewTarget, Severity};
use crate::worktree::GitRunner;

/// Per-file diff ceiling; a larger diff is skipped whole, never
/// partially included.
pub const MAX_DIFF_BYTES_PER_FILE: usize = 256 * 1024;
/// Cap on files included in the prompt / static lane per run.
pub const MAX_CHANGED_FILES: usize = 200;
/// Cap on prior-generation findings carried as prompt context.
pub const MAX_PRIOR_FINDINGS: usize = 100;
/// Raw changed-file names enumerated per prep (B14). Names beyond
/// this become `too_many_files` manifest entries without loading
/// any diff subprocess.
pub const MAX_RAW_CHANGED_FILES: usize = 1000;
/// Cumulative diff bytes loaded per prep (B14). Files beyond the
/// budget are skipped (`oversized_diff`) without loading.
pub const MAX_TOTAL_DIFF_BYTES: usize = 64 * 1024 * 1024;
/// Serializable snapshot version of `PrepBundle` (B5): a bundle
/// written by this daemon must replay identically in the Phase 2.4
/// eval harness without live GitHub or a live mirror.
pub const PREP_BUNDLE_SCHEMA_VERSION: u32 = 1;
/// Byte cap for the rendered skip manifest (security M3): the
/// manifest rides in every prompt round, so a many-thousand-file
/// PR must not be able to blow the prompt budget by itself.
pub const MAX_SKIP_MANIFEST_BYTES: usize = 8 * 1024;

/// Why a changed file was excluded from the bundle.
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
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SkippedFile {
    pub path: String,
    pub reason: SkipReason,
    pub bytes: usize,
}

/// One added line with its new-side (head) line number.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AddedLine {
    pub line: u32,
    pub text: String,
}

/// One included changed file: raw unified diff plus parsed added
/// lines for the static lane.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ChangedFile {
    pub path: String,
    pub orig_path: Option<String>,
    /// Single-letter git status (`A`/`M`/`D`/`R`/…).
    pub status: char,
    pub diff: String,
    pub added_lines: Vec<AddedLine>,
}

/// One prior-generation finding echoed as prompt context so the
/// finder can avoid re-reporting settled items.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PriorFinding {
    pub id: String,
    pub severity: Severity,
    pub category: Category,
    pub title: String,
    pub path: Option<String>,
    pub line: Option<u32>,
}

/// The complete daemon-built input for one engine run.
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
    /// One-line-per-file skip manifest for the prompt note and the
    /// template summary. Deterministic: prep order is git's diff
    /// order, which is path-sorted.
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

    /// Reviewable churn for bucket derivation: added plus
    /// deleted lines across included files' hunks. Skipped
    /// files contribute nothing (they hold no diff here);
    /// deleted and mode-only files are name-only in prep and
    /// contribute 0.
    pub fn reviewable_churn(&self) -> usize {
        self.changed_files.iter().map(file_churn).sum()
    }
}

/// Added plus deleted lines in one included file's hunks
/// (deleted and mode-only files carry no diff text: 0).
fn file_churn(file: &ChangedFile) -> usize {
    file.added_lines.len() + count_deleted_lines(&file.diff)
}

/// Sampling path class for [`sort_changed_files_by_priority`]:
/// production source (0) before tests (1) before docs (2).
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

/// L2 sampling order (limit-defaults §1.3): deterministic priority
/// order for the reviewable set — hunk-bearing files first, churn
/// descending, production source before tests before docs at equal
/// churn, name-only files (deleted / mode-only, empty diff in the
/// bundle) last, path ascending as the final tie-break. Ordering
/// only: nothing is dropped here (prep caps already applied).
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

/// Path text safe for the text summary/sticky: control
/// characters, backticks, and the HTML/marker sequences that
/// would let a crafted filename inject markdown lines are
/// neutralised (security M2).
/// ASCII-case-insensitive search returning a byte offset into
/// `haystack` itself. Needles here are pure ASCII, and ASCII
/// bytes never occur inside a multibyte UTF-8 sequence, so the
/// returned offset (and offset + needle len) always land on
/// char boundaries. Searching a `to_lowercase()` copy instead
/// would be unsound: lowercasing can change byte lengths
/// (e.g. U+212A → 'k'), shifting offsets into mid-char
/// positions of the original (security round 3 audit).
fn find_ascii_case_insensitive(haystack: &str, needle: &str) -> Option<usize> {
    let (h, n) = (haystack.as_bytes(), needle.as_bytes());
    if n.is_empty() || h.len() < n.len() {
        return None;
    }
    h.windows(n.len())
        .position(|window| window.eq_ignore_ascii_case(n))
}

fn manifest_display_path(path: &str) -> String {
    let mut cleaned: String = path
        .chars()
        .map(|c| if c.is_control() || c == '`' { '?' } else { c })
        .collect();
    // Break marker/HTML needles incl. whitespace/slash variants,
    // case-insensitively (N4).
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
    // Filenames can themselves carry credential-shaped text;
    // the manifest is a publication surface too (N3).
    super::static_analysis::redact_all_credential_patterns(&cleaned)
}

fn basename(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// `.env*` files (except exactly `.env.example`) may hold live
/// credentials: never diffed into a prompt, never readable via
/// tools. Shared with `tools` so the deny set cannot drift.
pub fn is_secret_path(path: &str) -> bool {
    // Case-insensitive `.env*` prefix (living spec): `.ENV`,
    // `.env.local`, `.envrc`, and fail-closed variants like
    // `.env_old`/`.env-backup` all deny; exactly `.env.example`
    // (any case) is the placeholder exception. The earlier
    // narrowed shape silently re-exposed `.env_old`-style names
    // (re-review N5).
    let lower = basename(path).to_lowercase();
    lower.starts_with(".env") && lower != ".env.example"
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

/// Path-only classification (no diff content needed). Secret files
/// win first so a `.env` inside `vendor/` still reports as a
/// secret, the more alarming reason.
pub fn classify_path_skip(path: &str) -> Option<SkipReason> {
    if is_secret_path(path) {
        return Some(SkipReason::SecretFile);
    }
    // Byte-pinned generator output (#754): seed-corpus fixture
    // payloads are excluded so lane budget lands on the
    // generator + pins. Directory-boundary prefix only — the
    // generator itself and sibling fixture dirs stay
    // examinable. Payloads remain readable via mirror tools;
    // this removes their inlined diffs from the prompt and
    // their churn from bucket sizing.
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

/// Added lines scanned for the generated marker (spec: the
/// marker in the diff head — generated files carry it at the
/// top; a marker deep in a hand-written file is just a comment
/// about codegen and must not skip the file from review).
const MAX_GENERATED_MARKER_ADDED_LINES: usize = 5;

/// Content-based generated check: the standard code-generated
/// marker inside the diff's first lines.
fn has_generated_marker(diff: &str) -> bool {
    // Added lines only (M8): a PR *removing* a marker must not
    // get its file skipped.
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
/// Header lines (`---`/`+++`), deletions, context, and
/// `\ No newline at end of file` markers are handled; a blank
/// line inside a hunk is a context line.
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
        // Inside a hunk every line is addition/deletion/context:
        // `---`/`+++` file headers only occur before the first
        // `@@`, where `new_line` is still `None`.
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

/// Count deleted lines inside hunks of a unified diff (the
/// removal counterpart of [`parse_added_lines`]). Only hunk
/// bodies count: `---` file headers precede the first `@@`
/// and never count, so headers-only (mode-only) diffs yield 0.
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

/// Build the prep bundle for `target` from the mirror. PR text is
/// passed in (already fetched by the caller through the GitHub
/// client); this function owns only git reads and classification.
///
/// B14 load discipline: names enumerate first (one subprocess);
/// path-classified files (secret/lockfile/vendor/generated suffix)
/// never load a diff; diffs load only while the raw-file, included-
/// file, and cumulative-bytes budgets admit them. `cancel` is
/// checked between files — an in-flight git call is bounded by the
/// runner timeout (documented GitRunner limitation).
/// Caller-supplied prep inputs beyond the pinned target: PR text
/// (fetched via the GitHub client by the caller) and the run's
/// cancellation token.
#[derive(Debug)]
pub struct PrepInputs<'a> {
    pub pr_title: &'a str,
    pub pr_body: &'a str,
    pub discussion: &'a str,
    pub prior_findings: Vec<PriorFinding>,
    pub cancel: Option<&'a CancellationToken>,
}

/// H0-ECHO prep timing sidecar (CAD-191): monotonic stage
/// walls from one `build_prep_timed` call. Deliberately NOT a
/// `PrepBundle` field — the bundle is a deterministic replay
/// snapshot that must replay identically, and monotonic
/// timings on it would poison bundle equality. The sidecar
/// rides engine inputs to capture assembly instead.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct PrepTimings {
    /// `build_prep` entry → `Ok` return (incl. the final
    /// priority sort/clone remainder, unattributed below).
    pub prep_ms: u64,
    /// Around the changed-name listing call only.
    pub prep_listing_ms: u64,
    /// Per-file fetch loop head → loop end: per-file
    /// `diff_file` awaits plus in-loop cap classification and
    /// parsing. Invariant: `prep_listing_ms + prep_fetch_ms
    /// <= prep_ms`.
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

/// [`build_prep`] plus its [`PrepTimings`] sidecar. Early `?`
/// returns (cancel/diff errors) produce no bundle and no
/// capture — timings are discarded with the error.
pub async fn build_prep_timed(
    mirror: &BareMirror,
    runner: &GitRunner,
    target: &ReviewTarget,
    inputs: PrepInputs<'_>,
) -> CaduceusResult<(PrepBundle, PrepTimings)> {
    let prep_start = std::time::Instant::now();
    let PrepInputs {
        pr_title,
        pr_body,
        discussion,
        prior_findings,
        cancel,
    } = inputs;
    let listing_start = std::time::Instant::now();
    let (names, listing_truncated) = mirror
        .diff_names_with_truncation(runner, &target.merge_base, &target.head_sha)
        .await?;
    let prep_listing_ms = elapsed_ms(listing_start);
    let fetch_start = std::time::Instant::now();
    let mut changed_files: Vec<ChangedFile> = Vec::new();
    let mut skipped_files: Vec<SkippedFile> = Vec::new();
    let mut total_diff_bytes: usize = 0;
    for (index, name) in names.into_iter().enumerate() {
        if let Some(token) = cancel {
            if token.is_cancelled() {
                return Err(CaduceusError::Cancelled);
            }
        }
        let path_skip = |bytes: usize| SkippedFile {
            path: name.path.clone(),
            reason: SkipReason::TooManyFiles,
            bytes,
        };
        if index >= MAX_RAW_CHANGED_FILES {
            skipped_files.push(path_skip(0));
            continue;
        }
        // Path-only reasons first: no diff subprocess for files
        // that can never be included.
        // Rename-from-secret (M8): the orig path is checked too,
        // or a renamed `.env` leaks its diff under a clean name.
        if name.orig_path.as_deref().is_some_and(is_secret_path) {
            skipped_files.push(SkippedFile {
                path: name.path,
                reason: SkipReason::SecretFile,
                bytes: 0,
            });
            continue;
        }
        if let Some(reason) = classify_path_skip(&name.path) {
            skipped_files.push(SkippedFile {
                path: name.path,
                reason,
                bytes: 0,
            });
            continue;
        }
        if changed_files.len() >= MAX_CHANGED_FILES {
            skipped_files.push(path_skip(0));
            continue;
        }
        if name.status == 'D' {
            // Deleted files carry no diff text and no added
            // lines (spec §1.1): the finder needs the name,
            // never the removed body.
            changed_files.push(ChangedFile {
                path: name.path,
                orig_path: name.orig_path,
                status: name.status,
                diff: String::new(),
                added_lines: Vec::new(),
            });
            continue;
        }
        if total_diff_bytes >= MAX_TOTAL_DIFF_BYTES {
            skipped_files.push(SkippedFile {
                path: name.path,
                reason: SkipReason::OversizedDiff,
                bytes: 0,
            });
            continue;
        }
        let diff_bytes = mirror
            .diff_file(runner, &target.merge_base, &target.head_sha, &name.path)
            .await?;
        let bytes = diff_bytes.len();
        total_diff_bytes = total_diff_bytes.saturating_add(bytes);
        let diff = String::from_utf8_lossy(&diff_bytes).into_owned();
        // Order (M8): path classes already applied above; then
        // binary, generated-marker, and only then size — so an
        // oversized lockfile/marker file reports its real reason.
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
                bytes,
            }),
            None => {
                // Mode-only changes carry no diff text either
                // (spec M8): header lines only, no hunks.
                let mode_only = !diff.contains("\n@@ ")
                    && (diff.contains("old mode") || diff.contains("new mode"));
                let (diff, added_lines) = if mode_only {
                    (String::new(), Vec::new())
                } else {
                    let added_lines = parse_added_lines(&diff);
                    (diff, added_lines)
                };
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
    if listing_truncated {
        // B14 degraded prep (spec M9): the changed-file listing
        // exceeded its byte cap, so the tail of the PR is
        // unknown — record that honestly in the manifest
        // instead of failing the whole run.
        skipped_files.push(SkippedFile {
            path: "(changed-file listing truncated at byte cap)".to_string(),
            reason: SkipReason::TooManyFiles,
            bytes: 0,
        });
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

/// Project a prior `ReviewResultV3` into prompt-context findings,
/// capped and with titles truncated for the prompt budget.
/// Titles and paths are extended-redacted at projection (B1):
/// native titles are already clean at minting, but migrated
/// v1/v2 titles were minted under the pre-extension narrow
/// set, and this projection egresses to the model gateway.
pub fn prior_findings_from(result: &ReviewResultV3) -> Vec<PriorFinding> {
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
