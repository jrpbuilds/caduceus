//! RepoTools (Phase 1 §1.3): the finder's read/search surface
//! over the bare mirror at the pinned head SHA.
//!
//! Security invariants (spec §1.3 + diff-security review):
//! - Paths are validated by the shared `path_rejection_reason`
//!   authority before any git call, and resolved through the
//!   daemon-side tree listing to a blob OID — model text never
//!   reaches a `<sha>:<path>` rev spec, and nothing is ever read
//!   from the filesystem.
//! - Secret files (`.env*` except `.env.example`) are denied in
//!   reads, listings, and search hits.
//! - Every output is capped; truncation is reported, never
//!   silent.
//!
//! Tool results are UNTRUSTED text: the loop wraps them labelled
//! and fence-escaped on every round (see `loop`).

use serde_json::json;

use crate::infra::error::{CaduceusError, CaduceusResult};
use crate::llm::ToolDef;
use crate::repo::mirror::{BareMirror, TreeEntry};
use crate::review::engine::prep::is_secret_path;
use crate::review::path_rejection_reason;
use crate::worktree::GitRunner;

/// `read_file` content cap in bytes (before line numbering).
pub const MAX_READ_FILE_BYTES: usize = 64 * 1024;
/// `read_file` served-line cap per call (m1).
pub const MAX_READ_FILE_LINES: usize = 400;
/// `search` hit cap per call.
pub const MAX_SEARCH_HITS: usize = 100;
/// `list_files` entry cap per call.
pub const MAX_LIST_FILES: usize = 500;
/// `file_diff` output cap in bytes.
pub const MAX_FILE_DIFF_BYTES: usize = 256 * 1024;
const MAX_SEARCH_PATTERN_BYTES: usize = 512;
const MAX_HIT_TEXT_CHARS: usize = 300;

/// One tool call's result: plain text the loop labels and
/// fence-escapes before returning it to the model, plus whether
/// any cap truncated the underlying data.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ToolResult {
    pub text: String,
    pub truncated: bool,
}

/// Mirror-backed tools pinned to one `(merge_base, head_sha)`.
#[derive(Clone)]
pub struct RepoTools {
    mirror: BareMirror,
    runner: GitRunner,
    head_sha: String,
    merge_base: String,
    tree: Vec<TreeEntry>,
    /// New-side paths renamed FROM a secret path (M8): their
    /// diffs can carry secret bytes, so `file_diff` denies them.
    renamed_from_secret: std::collections::HashSet<String>,
}

impl std::fmt::Debug for RepoTools {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RepoTools")
            .field("head_sha", &self.head_sha)
            .field("merge_base", &self.merge_base)
            .field("tree_entries", &self.tree.len())
            .finish_non_exhaustive()
    }
}

impl RepoTools {
    /// Load the tree listing at `head_sha` once; every tool then
    /// resolves paths against this snapshot.
    pub async fn new(
        mirror: BareMirror,
        runner: GitRunner,
        merge_base: &str,
        head_sha: &str,
    ) -> CaduceusResult<Self> {
        let tree = mirror.list_tree(&runner, head_sha).await?;
        let renamed_from_secret = mirror
            .diff_names(&runner, merge_base, head_sha)
            .await
            .map(|names| {
                names
                    .iter()
                    .filter(|n| n.orig_path.as_deref().is_some_and(is_secret_path))
                    .map(|n| n.path.clone())
                    .collect()
            })
            .unwrap_or_default();
        Ok(Self {
            mirror,
            runner,
            head_sha: head_sha.to_string(),
            merge_base: merge_base.to_string(),
            tree,
            renamed_from_secret,
        })
    }

    pub fn head_sha(&self) -> &str {
        &self.head_sha
    }

    /// Whether `path` exists in the pinned tree listing.
    pub fn contains_path(&self, path: &str) -> bool {
        self.lookup(path).is_some()
    }

    /// Tool schemas offered to the finder. Each takes exactly one
    /// string argument (`path` or `pattern`); `list_files` takes
    /// an optional `prefix`.
    pub fn tool_defs() -> Vec<ToolDef> {
        vec![
            ToolDef {
                name: "read_file".to_string(),
                description: "Read a text file at the PR head commit. Output is line-numbered (line|content) and capped at 64 KiB."
                    .to_string(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "path": {"type": "string", "description": "Repo-relative path, e.g. src/main.rs"}
                    },
                    "required": ["path"],
                    "additionalProperties": false
                }),
            },
            ToolDef {
                name: "list_files".to_string(),
                description: "List repo-relative file paths at the PR head commit, optionally under a prefix."
                    .to_string(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "prefix": {"type": "string", "description": "Optional directory prefix, e.g. src/"}
                    },
                    "additionalProperties": false
                }),
            },
            ToolDef {
                name: "search".to_string(),
                description: "Fixed-string search over file contents at the PR head commit. Returns path:line:text hits, capped at 100."
                    .to_string(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "pattern": {"type": "string", "description": "Literal text to find (not a regex)"}
                    },
                    "required": ["pattern"],
                    "additionalProperties": false
                }),
            },
            ToolDef {
                name: "file_diff".to_string(),
                description: "Unified diff for one file between the merge base and the PR head."
                    .to_string(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "path": {"type": "string", "description": "Repo-relative path, e.g. src/main.rs"}
                    },
                    "required": ["path"],
                    "additionalProperties": false
                }),
            },
        ]
    }

    pub(crate) fn validate_path(path: &str) -> CaduceusResult<()> {
        if path.starts_with(':') || path.chars().any(|c| matches!(c, '*' | '?' | '[')) {
            return Err(CaduceusError::Other(format!(
                "rejected path {path:?}: pathspec magic/glob characters are not allowed"
            )));
        }
        if let Some(reason) = path_rejection_reason(path) {
            return Err(CaduceusError::Other(format!(
                "rejected path {path:?}: {reason}"
            )));
        }
        if is_secret_path(path) {
            return Err(CaduceusError::Other(format!(
                "rejected path {path:?}: secret files are never readable"
            )));
        }
        Ok(())
    }

    fn lookup(&self, path: &str) -> Option<&TreeEntry> {
        self.tree.iter().find(|entry| entry.path == path)
    }

    /// Read a file at head, line-numbered, capped. A symlink blob
    /// yields its link text (the listing's blob is read by OID;
    /// targets are never followed).
    pub async fn read_file(&self, path: &str) -> CaduceusResult<ToolResult> {
        Self::validate_path(path)?;
        let entry = self
            .lookup(path)
            .ok_or_else(|| CaduceusError::Other(format!("no such file at head: {path}")))?;
        let bytes = self.mirror.read_blob(&self.runner, &entry.oid).await?;
        if bytes.contains(&0) {
            return Ok(ToolResult {
                text: format!("[binary file: {} bytes, content omitted]", bytes.len()),
                truncated: false,
            });
        }
        let total = bytes.len();
        let window = &bytes[..total.min(MAX_READ_FILE_BYTES)];
        let text = String::from_utf8_lossy(window);
        // m1: cap served lines as well as bytes, so many tiny
        // lines cannot inflate the numbered output unboundedly.
        let line_count = text.lines().count();
        let truncated = total > MAX_READ_FILE_BYTES || line_count > MAX_READ_FILE_LINES;
        let mut numbered = String::with_capacity(text.len());
        for (index, line) in text.lines().take(MAX_READ_FILE_LINES).enumerate() {
            numbered.push_str(&format!("{:>6}| {}\n", index + 1, line));
        }
        if truncated {
            numbered.push_str("[truncated at 64 KiB]\n");
        }
        Ok(ToolResult {
            text: numbered,
            truncated,
        })
    }

    /// Daemon-side line slice for evidence resolution: lines
    /// `start..=end` (1-based, inclusive) of the blob at `path`,
    /// resolved through the tree listing by OID. Returns the
    /// slice plus the file's total line count; ranges past EOF
    /// clamp to what exists.
    pub async fn read_lines(
        &self,
        path: &str,
        start: u32,
        end: u32,
    ) -> CaduceusResult<(Vec<String>, u32)> {
        Self::validate_path(path)?;
        if start == 0 || end < start {
            return Err(CaduceusError::Other(format!(
                "invalid line range {start}..={end}"
            )));
        }
        let entry = self
            .lookup(path)
            .ok_or_else(|| CaduceusError::Other(format!("no such file at head: {path}")))?;
        let bytes = self.mirror.read_blob(&self.runner, &entry.oid).await?;
        let text = String::from_utf8_lossy(&bytes);
        let lines: Vec<String> = text.lines().map(str::to_string).collect();
        let total = lines.len() as u32;
        let from = start.saturating_sub(1).min(total) as usize;
        let to = end.min(total) as usize;
        let slice: Vec<String> = if from >= to {
            Vec::new()
        } else {
            lines[from..to].to_vec()
        };
        Ok((slice, total))
    }

    /// List files (secret files excluded), sorted by path through
    /// the tree listing's own order.
    pub fn list_files(&self, prefix: Option<&str>) -> CaduceusResult<ToolResult> {
        // A trailing slash is directory-prefix syntax, not a
        // path component; normalise before validating/matching,
        // and match on component boundaries so "src" cannot
        // leak "srcfoo/..." (m5).
        let prefix = prefix.map(|p| p.trim_end_matches('/'));
        if let Some(prefix) = prefix {
            if !prefix.is_empty() {
                Self::validate_path(prefix)?;
            }
        }
        let mut matches: Vec<&TreeEntry> = self
            .tree
            .iter()
            .filter(|entry| !is_secret_path(&entry.path))
            .filter(|entry| match prefix {
                Some(prefix) if !prefix.is_empty() => {
                    entry.path == prefix || entry.path.starts_with(&format!("{prefix}/"))
                }
                _ => true,
            })
            .collect();
        let truncated = matches.len() > MAX_LIST_FILES;
        matches.truncate(MAX_LIST_FILES);
        let text = matches
            .iter()
            .map(|entry| entry.path.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        Ok(ToolResult { text, truncated })
    }

    /// Fixed-string search. Hits in secret files are filtered
    /// out after the git-side cap (a `.env` match never reaches
    /// the model, and the slot it consumed is not backfilled —
    /// the cap is a budget, not a quota).
    pub async fn search(&self, pattern: &str) -> CaduceusResult<ToolResult> {
        if pattern.is_empty() {
            return Err(CaduceusError::Other(
                "pattern must not be empty".to_string(),
            ));
        }
        if pattern.len() > MAX_SEARCH_PATTERN_BYTES {
            return Err(CaduceusError::Other(
                "pattern exceeds the maximum length".to_string(),
            ));
        }
        let hits = self
            .mirror
            .grep(&self.runner, &self.head_sha, pattern, MAX_SEARCH_HITS)
            .await?;
        let visible: Vec<_> = hits
            .into_iter()
            .filter(|hit| !is_secret_path(&hit.path))
            .collect();
        let truncated = visible.len() >= MAX_SEARCH_HITS;
        let mut text = String::new();
        for hit in &visible {
            let line: String = hit.text.chars().take(MAX_HIT_TEXT_CHARS).collect();
            text.push_str(&format!("{}:{}: {}\n", hit.path, hit.line, line));
        }
        Ok(ToolResult { text, truncated })
    }

    /// Unified diff for one path between the pinned endpoints.
    pub async fn file_diff(&self, path: &str) -> CaduceusResult<ToolResult> {
        Self::validate_path(path)?;
        if self.renamed_from_secret.contains(path) {
            return Err(CaduceusError::Other(format!(
                "rejected path {path:?}: renamed from a secret file"
            )));
        }
        let bytes = self
            .mirror
            .diff_file(&self.runner, &self.merge_base, &self.head_sha, path)
            .await?;
        if bytes.is_empty() {
            return Ok(ToolResult {
                text: format!("[no diff for {path} between merge base and head]"),
                truncated: false,
            });
        }
        let total = bytes.len();
        let truncated = total > MAX_FILE_DIFF_BYTES;
        let window = &bytes[..total.min(MAX_FILE_DIFF_BYTES)];
        // Lossy conversion tolerates a multi-byte sequence split
        // by the byte cap; the replacement char is acceptable in
        // display text at the truncation edge.
        let mut text = String::from_utf8_lossy(window).into_owned();
        if truncated {
            text.push_str("\n[diff truncated at 256 KiB]");
        }
        Ok(ToolResult { text, truncated })
    }
}
