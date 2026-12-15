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

use crate::infra::error::CaduceusResult;
use crate::repo::mirror::BareMirror;
use crate::review::{Category, ReviewResultV2, ReviewTarget, Severity};
use crate::worktree::GitRunner;

/// Per-file diff ceiling; a larger diff is skipped whole, never
/// partially included.
pub const MAX_DIFF_BYTES_PER_FILE: usize = 256 * 1024;
/// Cap on files included in the prompt / static lane per run.
pub const MAX_CHANGED_FILES: usize = 200;
/// Cap on prior-generation findings carried as prompt context.
pub const MAX_PRIOR_FINDINGS: usize = 100;

/// Why a changed file was excluded from the bundle.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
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

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SkippedFile {
    pub path: String,
    pub reason: SkipReason,
    pub bytes: usize,
}

/// One added line with its new-side (head) line number.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AddedLine {
    pub line: u32,
    pub text: String,
}

/// One included changed file: raw unified diff plus parsed added
/// lines for the static lane.
#[derive(Clone, Debug, PartialEq, Eq)]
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
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PriorFinding {
    pub id: String,
    pub severity: Severity,
    pub category: Category,
    pub title: String,
    pub path: Option<String>,
    pub line: Option<u32>,
}

/// The complete daemon-built input for one engine run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PrepBundle {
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
        self.skipped_files
            .iter()
            .map(|skipped| format!("- {} ({})", skipped.path, skipped.reason.as_str()))
            .collect::<Vec<_>>()
            .join("\n")
    }
}

fn basename(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// `.env*` files (except exactly `.env.example`) may hold live
/// credentials: never diffed into a prompt, never readable via
/// tools. Shared with `tools` so the deny set cannot drift.
pub fn is_secret_path(path: &str) -> bool {
    let base = basename(path);
    base.starts_with(".env") && base != ".env.example"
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
    if base.ends_with(".min.js")
        || base.ends_with(".min.css")
        || base.ends_with(".min.mjs")
        || base.ends_with(".map")
    {
        return Some(SkipReason::Generated);
    }
    None
}

/// Content-based generated check: the standard code-generated
/// marker inside the diff's first lines.
fn has_generated_marker(diff: &str) -> bool {
    diff.lines()
        .take(12)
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

/// Build the prep bundle for `target` from the mirror. PR text is
/// passed in (already fetched by the caller through the GitHub
/// client); this function owns only git reads and classification.
pub async fn build_prep(
    mirror: &BareMirror,
    runner: &GitRunner,
    target: &ReviewTarget,
    pr_title: &str,
    pr_body: &str,
    discussion: &str,
    prior_findings: Vec<PriorFinding>,
) -> CaduceusResult<PrepBundle> {
    let raw_files = mirror
        .diff_files(runner, &target.merge_base, &target.head_sha)
        .await?;
    let mut changed_files: Vec<ChangedFile> = Vec::new();
    let mut skipped_files: Vec<SkippedFile> = Vec::new();
    for raw in raw_files {
        let bytes = raw.diff.len();
        let diff = String::from_utf8_lossy(&raw.diff).into_owned();
        // Secret files are checked before any content heuristic so
        // their diff text is never inspected for classification;
        // the remaining path-only reasons come last.
        let skip = if is_secret_path(&raw.path) {
            Some(SkipReason::SecretFile)
        } else if bytes > MAX_DIFF_BYTES_PER_FILE {
            Some(SkipReason::OversizedDiff)
        } else if is_binary_diff(&diff) {
            Some(SkipReason::Binary)
        } else if has_generated_marker(&diff) {
            Some(SkipReason::Generated)
        } else {
            classify_path_skip(&raw.path)
        };
        match skip {
            Some(reason) => skipped_files.push(SkippedFile {
                path: raw.path,
                reason,
                bytes,
            }),
            None if changed_files.len() >= MAX_CHANGED_FILES => {
                skipped_files.push(SkippedFile {
                    path: raw.path,
                    reason: SkipReason::TooManyFiles,
                    bytes,
                });
            }
            None => {
                let added_lines = parse_added_lines(&diff);
                changed_files.push(ChangedFile {
                    path: raw.path,
                    orig_path: raw.orig_path,
                    status: raw.status,
                    diff,
                    added_lines,
                });
            }
        }
    }
    Ok(PrepBundle {
        target: target.clone(),
        pr_title: pr_title.to_string(),
        pr_body: pr_body.to_string(),
        discussion: discussion.to_string(),
        changed_files,
        skipped_files,
        prior_findings,
    })
}

/// Project a prior `ReviewResultV2` into prompt-context findings,
/// capped and with titles truncated for the prompt budget.
pub fn prior_findings_from(result: &ReviewResultV2) -> Vec<PriorFinding> {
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
            title: finding.title.chars().take(160).collect(),
            path: finding.path.clone(),
            line: finding.line,
        })
        .collect()
}
