//! RepoTools: the finder's read/search surface
//! over the bare mirror at the pinned head SHA.
//!
//! Security invariants:
//! - Paths are validated by the shared `path_rejection_reason`
//!   authority before any git call, and resolved through the
//!   daemon-side tree listing to a blob OID — model text never
//!   reaches a `<sha>:<path>` rev spec, and nothing is ever read
//!   from the filesystem.
//! - Secret files (`is_secret_path`: `.env*` except documented
//!   placeholders, plus key/credential filenames) are denied in
//!   reads, listings, and search hits.
//! - Every output is capped; truncation is reported, never
//!   silent.
//!
//! Tool results are UNTRUSTED text: the loop wraps them labelled
//! and fence-escaped on every round (see `loop`).

use serde::Serialize;
use serde_json::json;

use crate::infra::error::{CaduceusError, CaduceusResult};
use crate::llm::ToolDef;
use crate::repo::mirror::{
    BareMirror, DiffListingDegradation, TreeEntry, MAX_DIFF_NAMES_BYTES, MAX_GREP_OUTPUT_BYTES,
};
use crate::review::engine::prep::is_secret_path;
use crate::review::engine::static_analysis::redact_all_credential_patterns;
use crate::review::path_rejection_reason;
use crate::worktree::GitRunner;

/// `read_file` content cap in bytes (before line numbering).
pub const MAX_READ_FILE_BYTES: usize = 64 * 1024;
/// `read_file` served-line cap per call.
pub const MAX_READ_FILE_LINES: usize = 400;
/// Hard cap on owned lines materialised by one `read_lines`
/// call: counting continues past the cap, allocation does not.
pub const MAX_READ_LINES_COLLECTED: usize = 512;
/// `search` hit cap per call.
pub const MAX_SEARCH_HITS: usize = 100;
/// Rendered `search` output cap: 100 hits × 5 context lines
/// must not dump tens of KiB into append-only history.
pub const MAX_SEARCH_OUTPUT_BYTES: usize = 32 * 1024;
/// Default `search` context lines on each side of a match.
pub const DEFAULT_SEARCH_CONTEXT_LINES: u32 = 2;
/// Hard cap on `search` context lines (schema has no maximum).
pub const MAX_SEARCH_CONTEXT_LINES: u32 = 5;
/// `list_files` entry cap per call.
pub const MAX_LIST_FILES: usize = 500;
/// `file_diff` output cap in bytes.
pub const MAX_FILE_DIFF_BYTES: usize = 256 * 1024;
const MAX_SEARCH_PATTERN_BYTES: usize = 512;
const MAX_HIT_TEXT_CHARS: usize = 300;
/// Directory components that must never be a `search` path prefix
/// (parent or exact): hits would otherwise walk credential stores.
const SECRET_SEARCH_DIRS: &[&str] = &[".gnupg", ".ssh", ".aws", ".kube", ".docker"];
/// Total byte bound for the shared blob cache: on
/// overflow the cache flushes whole (waste-only — correctness
/// never depends on retention). Sized at 4x the largest blob
/// the mirror serves (16 MiB).
const MAX_BLOB_CACHE_BYTES: usize = 64 * 1024 * 1024;

/// One tool call's result: plain text the loop labels and
/// fence-escapes before returning it to the model, plus whether
/// any cap truncated the underlying data.
///
/// `withheld` is true only for a deleted-file `file_diff` stub.
/// Coverage credit keys off this flag, never the stub text: a
/// live file may contain the same words.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ToolResult {
    pub text: String,
    pub truncated: bool,
    pub withheld: bool,
    /// 1-based inclusive window actually served by `read_file`;
    /// `None` for non-reads, binary stubs, empty files, and past-EOF.
    pub served_span: Option<(u32, u32)>,
    /// True only for the past-EOF `read_file` notice; the loop
    /// keys coverage and evidence off this flag, never the notice text.
    pub past_eof: bool,
}

/// Closed failure class for a classified span read (capture
/// `span_read`): the leg that rejected the read, never message
/// text. Unit variants only, so nothing but the tag can reach
/// capture or a request.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SpanReadFailure {
    InvalidPath,
    SecretDenied,
    InvalidRange,
    BlobError,
}

/// Typed `read_lines` failure, classified by leg at the throw
/// site. `BlobError` retains the underlying error for
/// in-process diagnostics only: no log site consumes it (the
/// decided policy is no log, so there is nothing to scrub),
/// and capture carries only the closed `SpanReadFailure` tag.
#[derive(Debug)]
pub enum ReadLinesError {
    InvalidPath,
    SecretDenied,
    InvalidRange,
    BlobError(CaduceusError),
}

impl ReadLinesError {
    /// The closed capture tag for this leg; the payload (if
    /// any) stays behind at this layer.
    pub fn span_read_failure(&self) -> SpanReadFailure {
        match self {
            Self::InvalidPath => SpanReadFailure::InvalidPath,
            Self::SecretDenied => SpanReadFailure::SecretDenied,
            Self::InvalidRange => SpanReadFailure::InvalidRange,
            Self::BlobError(_) => SpanReadFailure::BlobError,
        }
    }
}

/// Multi-entry path -> blob-bytes cache shared across clones,
/// paired with its total cached bytes for the
/// `MAX_BLOB_CACHE_BYTES` bound (alias keeps the field type
/// under clippy's complexity threshold).
type BlobCache = std::sync::Arc<
    std::sync::Mutex<(
        std::collections::HashMap<String, std::sync::Arc<Vec<u8>>>,
        usize,
    )>,
>;

/// Path -> full-blob redacted text, shared across clones and
/// flushed with `blob_cache` (waste-only). Multi-hit searches
/// redact each blob once, then slice windows from the cache.
type RedactCache =
    std::sync::Arc<std::sync::Mutex<std::collections::HashMap<String, std::sync::Arc<str>>>>;

/// Memoised `read_lines` slices by exact call inputs, shared
/// across clones (alias keeps the field type under clippy's
/// complexity threshold).
type LinesCache =
    std::sync::Arc<std::sync::Mutex<std::collections::HashMap<String, (Vec<String>, u32)>>>;

/// Mirror-backed tools pinned to one `(merge_base, head_sha)`.
#[derive(Clone)]
pub struct RepoTools {
    mirror: BareMirror,
    runner: GitRunner,
    head_sha: String,
    merge_base: String,
    tree: Vec<TreeEntry>,
    /// New-side paths renamed FROM a secret path: their
    /// diffs can carry secret bytes, so every content tool
    /// denies them.
    renamed_from_secret: std::collections::HashSet<String>,
    /// Paths deleted between merge base and head (status 'D'):
    /// prep strips their diffs entirely, so file_diff must not
    /// re-serve removed-side content through the tool (egress
    /// parity with prep).
    deleted_paths: std::collections::HashSet<String>,
    /// Path -> tree index for O(1) lookup: the tree listing may
    /// hold 100k+ entries per span otherwise.
    tree_index: std::collections::HashMap<String, usize>,
    /// Tree listing hit its byte cap: listings
    /// served by `list_files` are a prefix of the real tree.
    tree_listing_truncated: bool,
    /// Multi-entry blob-bytes cache: every lane and
    /// the verifier share this per-run instance, so repeated
    /// spans/reads on one path — interleaved with others —
    /// cost one subprocess pair per distinct path per run.
    blob_cache: BlobCache,
    redact_cache: RedactCache,
    /// Memoised Ok tool results by exact call inputs. The
    /// mirror is pinned to one `(merge_base, head_sha)` and
    /// blobs are content-addressed, so a repeated call computes
    /// byte-identical output; serving the memo changes no
    /// served byte, only skips the git subprocess. Errors are
    /// never memoised (a fault may clear on retry).
    result_cache: std::sync::Arc<std::sync::Mutex<std::collections::HashMap<String, ToolResult>>>,
    /// Memoised Ok `read_lines` slices by `(path, start, end)`;
    /// same pinned-mirror argument as `result_cache`.
    lines_cache: LinesCache,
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
        Self::new_with_diff_names_cap(mirror, runner, merge_base, head_sha, MAX_DIFF_NAMES_BYTES)
            .await
    }

    /// [`Self::new`] against an explicit diff-names byte cap:
    /// the seam that lets tests drive the fail-closed
    /// degraded-listing path without generating a listing
    /// past the production cap. Production callers use
    /// [`Self::new`] (const cap).
    pub async fn new_with_diff_names_cap(
        mirror: BareMirror,
        runner: GitRunner,
        merge_base: &str,
        head_sha: &str,
        diff_names_cap_bytes: usize,
    ) -> CaduceusResult<Self> {
        let (tree, tree_listing_truncated) =
            mirror.list_tree_with_truncation(&runner, head_sha).await?;
        // Fail closed: if the rename deny-set
        // cannot be built, construction fails rather than
        // silently disarming the deny. Degraded listings also fail
        // closed: a prefix-only deny-set would leave
        // renamed secrets beyond the cap readable.
        let (diff_name_list, degradation) = mirror
            .diff_names_with_truncation_capped(&runner, merge_base, head_sha, diff_names_cap_bytes)
            .await?;
        if degradation != DiffListingDegradation::None {
            // Distinct operation tag: classify_error treats this
            // deterministic-per-(base,head) failure as Terminal
            // (retry cannot succeed) while ordinary git faults
            // on the same endpoint stay Infrastructure.
            return Err(CaduceusError::Git {
                operation: "mirror-diff-names-truncated",
                stderr: format!(
                    "changed-file listing degraded ({degradation:?}); renamed-secret deny-set would be incomplete"
                ),
            });
        }
        let renamed_from_secret = diff_name_list
            .iter()
            .filter(|n| n.orig_path.as_deref().is_some_and(is_secret_path))
            .map(|n| n.path.clone())
            .collect();
        let deleted_paths = diff_name_list
            .iter()
            .filter(|n| n.status == 'D')
            .map(|n| n.path.clone())
            .collect();
        let tree_index = tree
            .iter()
            .enumerate()
            .map(|(i, e)| (e.path.clone(), i))
            .collect();
        Ok(Self {
            mirror,
            runner,
            head_sha: head_sha.to_string(),
            merge_base: merge_base.to_string(),
            tree,
            renamed_from_secret,
            deleted_paths,
            tree_index,
            tree_listing_truncated,
            blob_cache: std::sync::Arc::new(std::sync::Mutex::new((
                std::collections::HashMap::new(),
                0,
            ))),
            redact_cache: std::sync::Arc::new(std::sync::Mutex::new(
                std::collections::HashMap::new(),
            )),
            result_cache: std::sync::Arc::new(std::sync::Mutex::new(
                std::collections::HashMap::new(),
            )),
            lines_cache: std::sync::Arc::new(std::sync::Mutex::new(
                std::collections::HashMap::new(),
            )),
        })
    }

    pub fn head_sha(&self) -> &str {
        &self.head_sha
    }

    /// Tool schemas offered to the finder. `read_file` and `search`
    /// take optional range/scope integers; bounds live in Rust,
    /// never in JSON Schema (`minimum`/`maximum` reject on Anthropic).
    pub fn tool_defs() -> Vec<ToolDef> {
        vec![
            ToolDef {
                name: "read_file".to_string(),
                description: "Read a text file at PR head. Line-numbered output (line|content), capped at 64 KiB / 400 lines per call. Optional start_line/end_line paginate."
                    .to_string(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "path": {"type": "string", "description": "Repo-relative path, e.g. src/main.rs"},
                        "start_line": {"type": "integer", "description": "1-based inclusive start line (default 1)"},
                        "end_line": {"type": "integer", "description": "1-based inclusive end line (capped at 400 lines / 64 KiB per call)"}
                    },
                    "required": ["path"],
                    "additionalProperties": false
                }),
            },
            ToolDef {
                name: "list_files".to_string(),
                description: "List repo-relative file paths at PR head, optionally under a prefix."
                    .to_string(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "prefix": {"type": "string", "description": "Optional prefix, e.g. src/"}
                    },
                    "additionalProperties": false
                }),
            },
            ToolDef {
                name: "search".to_string(),
                description: "Fixed-string search over file contents at PR head. Returns path:line:text hits, capped at 100. Optional path prefix and context_lines (default 2, max 5)."
                    .to_string(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "pattern": {"type": "string", "description": "Literal text to find (not a regex)"},
                        "path": {"type": "string", "description": "Optional repo-relative file or directory prefix, e.g. src/review/"},
                        "context_lines": {"type": "integer", "description": "Optional context lines before and after each match (default 2, max 5)"}
                    },
                    "required": ["pattern"],
                    "additionalProperties": false
                }),
            },
            ToolDef {
                name: "file_diff".to_string(),
                description: "Unified diff for one file, merge base to PR head."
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
        self.tree_index.get(path).and_then(|&i| self.tree.get(i))
    }

    fn deny_renamed_secret(&self, path: &str) -> CaduceusResult<()> {
        if self.renamed_from_secret.contains(path) {
            return Err(CaduceusError::Other(format!(
                "rejected path {path:?}: renamed from a secret file"
            )));
        }
        Ok(())
    }

    fn deny_secret_search_prefix(&self, prefix: &str) -> CaduceusResult<()> {
        if is_secret_search_prefix(prefix) {
            return Err(CaduceusError::Other(format!(
                "rejected path {prefix:?}: secret files are never readable"
            )));
        }
        Ok(())
    }

    fn cache_get(&self, key: &str) -> Option<ToolResult> {
        self.result_cache.lock().ok()?.get(key).cloned()
    }

    fn cache_put(&self, key: String, value: &ToolResult) {
        if let Ok(mut cache) = self.result_cache.lock() {
            cache.insert(key, value.clone());
        }
    }

    /// Blob bytes for `path` through the multi-entry cache:
    /// interleaved spans/reads across paths (verifier evidence
    /// windows, cross-lane reads) cost one subprocess pair per
    /// distinct path per run instead of per call. Bounded by
    /// `MAX_BLOB_CACHE_BYTES` (flush-all on overflow; a blob
    /// larger than the bound serves uncached). Errors are
    /// never cached. Callers validate/deny before this leg.
    async fn blob_bytes(&self, path: &str) -> CaduceusResult<std::sync::Arc<Vec<u8>>> {
        if let Ok(cache) = self.blob_cache.lock() {
            if let Some(bytes) = cache.0.get(path) {
                return Ok(std::sync::Arc::clone(bytes));
            }
        }
        let entry = self
            .lookup(path)
            .ok_or_else(|| CaduceusError::Other(format!("no such file at head: {path}")))?;
        let bytes = std::sync::Arc::new(self.mirror.read_blob(&self.runner, &entry.oid).await?);
        if bytes.len() <= MAX_BLOB_CACHE_BYTES {
            let mut flushed = false;
            if let Ok(mut cache) = self.blob_cache.lock() {
                if cache.1 + bytes.len() > MAX_BLOB_CACHE_BYTES {
                    cache.0.clear();
                    cache.1 = 0;
                    flushed = true;
                }
                // Concurrent duplicate fetches of one path can
                // over-count the total (last insert wins);
                // the bound only flushes earlier — waste-only.
                cache.1 += bytes.len();
                cache
                    .0
                    .insert(path.to_string(), std::sync::Arc::clone(&bytes));
            }
            if flushed {
                if let Ok(mut redact) = self.redact_cache.lock() {
                    redact.clear();
                }
            }
        }
        Ok(bytes)
    }

    /// Redact the full blob once, then slice. Window-then-redact
    /// leaks PEM bodies and split Bearer tokens whose header
    /// sits outside the served lines. Cached per path next to
    /// `blob_cache` so a multi-hit search does not re-scan.
    fn redacted_blob_text(&self, path: &str, bytes: &[u8]) -> std::sync::Arc<str> {
        if let Ok(cache) = self.redact_cache.lock() {
            if let Some(text) = cache.get(path) {
                return std::sync::Arc::clone(text);
            }
        }
        let raw = String::from_utf8_lossy(bytes);
        let redacted: std::sync::Arc<str> =
            std::sync::Arc::from(redact_all_credential_patterns(&raw));
        if let Ok(mut cache) = self.redact_cache.lock() {
            cache.insert(path.to_string(), std::sync::Arc::clone(&redacted));
        }
        redacted
    }

    /// Read a file at head, line-numbered, capped. A symlink blob
    /// yields its link text (the listing's blob is read by OID;
    /// targets are never followed).
    pub async fn read_file(&self, path: &str) -> CaduceusResult<ToolResult> {
        self.read_file_range(path, None, None).await
    }

    /// Like [`Self::read_file`], serving `start_line..=end_line`
    /// (1-based, inclusive). Caps still bind per call (400 lines /
    /// 64 KiB). `None` start defaults to 1; `None` end runs until a
    /// cap or EOF. Past-EOF requests return a notice and do not
    /// credit evidence.
    pub async fn read_file_range(
        &self,
        path: &str,
        start_line: Option<u32>,
        end_line: Option<u32>,
    ) -> CaduceusResult<ToolResult> {
        Self::validate_path(path)?;
        self.deny_renamed_secret(path)?;
        if start_line == Some(0) {
            return Err(CaduceusError::Other(
                "start_line must be a 1-based line number".to_string(),
            ));
        }
        let start = start_line.unwrap_or(1);
        if let Some(end) = end_line {
            if end < start {
                return Err(CaduceusError::Other(
                    "end_line must be >= start_line".to_string(),
                ));
            }
        }
        let end_key = end_line.map(|end| end.to_string()).unwrap_or_default();
        let key = format!("read_file\0{path}\0{start}\0{end_key}");
        if let Some(cached) = self.cache_get(&key) {
            return Ok(cached);
        }
        // Through the shared blob cache: pagination reuses the
        // same pinned blob, so later windows cost no extra git.
        let bytes = self.blob_bytes(path).await?;
        let result = if bytes.contains(&0) {
            ToolResult {
                text: format!("[binary file: {} bytes, content omitted]", bytes.len()),
                truncated: false,
                withheld: false,
                served_span: None,
                past_eof: false,
            }
        } else {
            let redacted = self.redacted_blob_text(path, &bytes);
            let window = collect_read_window(&redacted, start, end_line);
            let past_eof = if window.total_lines == 0 {
                start > 1
            } else {
                start > window.total_lines
            };
            if past_eof {
                ToolResult {
                    text: format!(
                        "[file has {} lines; requested start_line {start} is past EOF]",
                        window.total_lines
                    ),
                    truncated: false,
                    withheld: false,
                    served_span: None,
                    past_eof: true,
                }
            } else {
                render_read_window(&window, start, start_line.is_some() || end_line.is_some())
            }
        };
        self.cache_put(key, &result);
        Ok(result)
    }

    /// Daemon-side line slice for evidence resolution: lines
    /// `start..=end` (1-based, inclusive) of the blob at `path`,
    /// resolved through the tree listing by OID. Returns the
    /// slice plus the file's total line count; ranges past EOF
    /// clamp to what exists. Failures classify by leg into
    /// `ReadLinesError`; the range leg drops its message text.
    pub async fn read_lines(
        &self,
        path: &str,
        start: u32,
        end: u32,
    ) -> Result<(Vec<String>, u32), ReadLinesError> {
        Self::validate_path(path).map_err(|_| ReadLinesError::InvalidPath)?;
        self.deny_renamed_secret(path)
            .map_err(|_| ReadLinesError::SecretDenied)?;
        if start == 0 || end < start {
            return Err(ReadLinesError::InvalidRange);
        }
        let key = format!("read_lines\0{path}\0{start}\0{end}");
        if let Ok(cache) = self.lines_cache.lock() {
            if let Some(hit) = cache.get(&key) {
                return Ok(hit.clone());
            }
        }
        let bytes = self
            .blob_bytes(path)
            .await
            .map_err(ReadLinesError::BlobError)?;
        // Stream lines over the byte slice (`str::lines` semantics:
        // LF, optional CR stripped, no trailing empty line) —
        // counting every line but allocating only the requested
        // range: a 16 MiB newline blob must not materialise
        // millions of owned Strings.
        let text = String::from_utf8_lossy(&bytes);
        let mut slice: Vec<String> = Vec::new();
        let mut total: u32 = 0;
        for line in text.lines() {
            total += 1;
            // Collection cap: a model-supplied end of u32::MAX must never
            // materialise the whole blob as owned Strings.
            // Counting continues (cheap &str iteration); only
            // allocation stops. Callers needing a window read
            // a bounded range.
            if total >= start && total <= end && slice.len() < MAX_READ_LINES_COLLECTED {
                slice.push(line.to_string());
            }
        }
        if let Ok(mut cache) = self.lines_cache.lock() {
            cache.insert(key, (slice.clone(), total));
        }
        Ok((slice, total))
    }

    /// List files (secret files excluded), sorted by path through
    /// the tree listing's own order.
    pub fn list_files(&self, prefix: Option<&str>) -> CaduceusResult<ToolResult> {
        // A trailing slash is directory-prefix syntax, not a
        // path component; normalise before validating/matching,
        // and match on component boundaries so "src" cannot
        // leak "srcfoo/...".
        let prefix = prefix.map(|p| p.trim_end_matches('/'));
        if let Some(prefix) = prefix {
            if !prefix.is_empty() {
                Self::validate_path(prefix)?;
            }
        }
        let key = format!("list_files\0{}", prefix.unwrap_or(""));
        if let Some(cached) = self.cache_get(&key) {
            return Ok(cached);
        }
        let mut matches: Vec<&TreeEntry> = self
            .tree
            .iter()
            .filter(|entry| {
                !is_secret_path(&entry.path) && !self.renamed_from_secret.contains(&entry.path)
            })
            .filter(|entry| match prefix {
                Some(prefix) if !prefix.is_empty() => {
                    entry.path == prefix || entry.path.starts_with(&format!("{prefix}/"))
                }
                _ => true,
            })
            .collect();
        let truncated = matches.len() > MAX_LIST_FILES;
        matches.truncate(MAX_LIST_FILES);
        // Filenames can themselves carry credential-shaped text;
        // mask before serving, mirroring the publication-side
        // path redactor (sticky rendering).
        let mut text = matches
            .iter()
            .map(|entry| redact_all_credential_patterns(&entry.path))
            .collect::<Vec<_>>()
            .join("\n");
        if self.tree_listing_truncated {
            if !text.is_empty() {
                text.push('\n');
            }
            text.push_str("[tree listing truncated at byte cap; some paths unavailable]");
        }
        let result = ToolResult {
            text,
            truncated: truncated || self.tree_listing_truncated,
            withheld: false,
            served_span: None,
            past_eof: false,
        };
        self.cache_put(key, &result);
        Ok(result)
    }

    /// Fixed-string search. Hits in secret files are filtered
    /// out after the git-side cap (a `.env` match never reaches
    /// the model, and the slot it consumed is not backfilled —
    /// the cap is a budget, not a quota). Default context is
    /// [`DEFAULT_SEARCH_CONTEXT_LINES`].
    pub async fn search(&self, pattern: &str) -> CaduceusResult<ToolResult> {
        self.search_scoped(pattern, None, DEFAULT_SEARCH_CONTEXT_LINES)
            .await
    }

    /// Like [`Self::search`], with an optional path prefix and
    /// explicit context width. `context_lines` above
    /// [`MAX_SEARCH_CONTEXT_LINES`] is rejected.
    pub async fn search_scoped(
        &self,
        pattern: &str,
        path: Option<&str>,
        context_lines: u32,
    ) -> CaduceusResult<ToolResult> {
        self.search_with_options(pattern, path, context_lines, MAX_GREP_OUTPUT_BYTES)
            .await
    }

    /// Like [`Self::search`], with the mirror grep byte cap as a
    /// parameter (test seam; production delegates the const).
    /// Fetches one sentinel hit past the serve cap so the
    /// hit-count flag is exact at the boundary: an exactly-100
    /// complete search does not flag, and a secret-complete
    /// search (every raw hit withheld by policy) reads complete.
    pub async fn search_with_grep_output_cap(
        &self,
        pattern: &str,
        cap_bytes: usize,
    ) -> CaduceusResult<ToolResult> {
        self.search_with_options(pattern, None, DEFAULT_SEARCH_CONTEXT_LINES, cap_bytes)
            .await
    }

    async fn search_with_options(
        &self,
        pattern: &str,
        path: Option<&str>,
        context_lines: u32,
        cap_bytes: usize,
    ) -> CaduceusResult<ToolResult> {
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
        if context_lines > MAX_SEARCH_CONTEXT_LINES {
            return Err(CaduceusError::Other(
                "context_lines exceeds the maximum".to_string(),
            ));
        }
        // Strip at most one trailing `/` so `"/"` / `"///"` stay
        // non-empty and still run `validate_path`. Validate the
        // original whenever it is non-empty.
        let prefix = match path {
            Some(raw) if !raw.is_empty() => {
                let stripped = raw.strip_suffix('/').unwrap_or(raw);
                let to_validate = if stripped.is_empty() { raw } else { stripped };
                Self::validate_path(to_validate)?;
                if !stripped.is_empty() {
                    self.deny_renamed_secret(stripped)?;
                    self.deny_secret_search_prefix(stripped)?;
                }
                Some(stripped).filter(|p| !p.is_empty())
            }
            _ => None,
        };
        let prefix_key = prefix.unwrap_or("");
        let key = format!("search\0{cap_bytes}\0{pattern}\0{prefix_key}\0{context_lines}");
        if let Some(cached) = self.cache_get(&key) {
            return Ok(cached);
        }
        let pathspec = prefix.filter(|p| !p.is_empty());
        let (raw, byte_truncated) = self
            .mirror
            .grep_with_truncation_pathspec(
                &self.runner,
                &self.head_sha,
                pattern,
                MAX_SEARCH_HITS + 1,
                cap_bytes,
                pathspec,
            )
            .await?;
        let mut visible: Vec<_> = raw
            .into_iter()
            .filter(|hit| {
                !is_secret_path(&hit.path) && !self.renamed_from_secret.contains(&hit.path)
            })
            .collect();
        let hits_truncated = visible.len() > MAX_SEARCH_HITS;
        visible.truncate(MAX_SEARCH_HITS);
        // S2b (flag-only): a visible hit longer than the serve
        // cap loses text beyond MAX_HIT_TEXT_CHARS; report that
        // instead of serving the prefix as complete.
        let long_hit = visible
            .iter()
            .any(|hit| hit.text.chars().count() > MAX_HIT_TEXT_CHARS);
        let mut text = String::new();
        let mut output_capped = false;
        for (idx, hit) in visible.iter().enumerate() {
            let block = self
                .render_search_hit(hit, context_lines, idx + 1 < visible.len())
                .await;
            if text.len().saturating_add(block.len()) > MAX_SEARCH_OUTPUT_BYTES {
                output_capped = true;
                if text.is_empty() {
                    let mut cut = MAX_SEARCH_OUTPUT_BYTES.min(block.len());
                    while cut > 0 && !block.is_char_boundary(cut) {
                        cut -= 1;
                    }
                    text.push_str(&block[..cut]);
                }
                break;
            }
            text.push_str(&block);
        }
        if output_capped {
            text.push_str("[truncated at 32 KiB]\n");
        }
        let truncated = hits_truncated || byte_truncated || long_hit || output_capped;
        let result = ToolResult {
            text,
            truncated,
            withheld: false,
            served_span: None,
            past_eof: false,
        };
        self.cache_put(key, &result);
        Ok(result)
    }

    async fn render_search_hit(
        &self,
        hit: &crate::repo::mirror::GrepHit,
        context_lines: u32,
        more_hits: bool,
    ) -> String {
        let path_shown = redact_all_credential_patterns(&hit.path);
        let fallback = || {
            let capped: String = hit.text.chars().take(MAX_HIT_TEXT_CHARS).collect();
            let line = redact_all_credential_patterns(&capped);
            format!("{path_shown}:{}: {line}\n", hit.line)
        };
        let Ok(bytes) = self.blob_bytes(&hit.path).await else {
            return fallback();
        };
        if bytes.contains(&0) {
            return fallback();
        }
        let redacted = self.redacted_blob_text(&hit.path, &bytes);
        let start = hit.line.saturating_sub(context_lines).max(1);
        let end = hit.line.saturating_add(context_lines);
        let mut out = String::new();
        let mut n = 0u32;
        let mut any = false;
        for line in source_lines(&redacted) {
            n += 1;
            if n < start {
                continue;
            }
            if n > end {
                break;
            }
            any = true;
            let capped: String = line.chars().take(MAX_HIT_TEXT_CHARS).collect();
            let sep = if n == hit.line { ':' } else { '-' };
            out.push_str(&format!("{path_shown}:{n}{sep} {capped}\n"));
        }
        if !any {
            return fallback();
        }
        // Context windows use `--` between hits; the compact
        // one-line form must not, or a 100-hit search doubles
        // its line count.
        if more_hits && context_lines > 0 {
            out.push_str("--\n");
        }
        out
    }

    /// Unified diff for one path between the pinned endpoints.
    pub async fn file_diff(&self, path: &str) -> CaduceusResult<ToolResult> {
        Self::validate_path(path)?;
        if self.renamed_from_secret.contains(path) {
            return Err(CaduceusError::Other(format!(
                "rejected path {path:?}: renamed from a secret file"
            )));
        }
        let key = format!("file_diff\0{path}");
        if let Some(cached) = self.cache_get(&key) {
            return Ok(cached);
        }
        // Prep carries no diff text for deletions; serving
        // the removal diff here would re-expose every removed
        // line (credentials included) through the tool.
        let result = if self.deleted_paths.contains(path) {
            ToolResult {
                text: format!(
                    "[file {} deleted between merge base and head; content withheld]",
                    redact_all_credential_patterns(path)
                ),
                truncated: false,
                withheld: true,
                served_span: None,
                past_eof: false,
            }
        } else {
            let bytes = self
                .mirror
                .diff_file(&self.runner, &self.merge_base, &self.head_sha, path)
                .await?;
            if bytes.is_empty() {
                ToolResult {
                    text: format!(
                        "[no diff for {} between merge base and head]",
                        redact_all_credential_patterns(path)
                    ),
                    truncated: false,
                    withheld: false,
                    served_span: None,
                    past_eof: false,
                }
            } else {
                let total = bytes.len();
                let truncated = total > MAX_FILE_DIFF_BYTES;
                let window = &bytes[..total.min(MAX_FILE_DIFF_BYTES)];
                // Lossy conversion tolerates a multi-byte sequence split
                // by the byte cap; the replacement char is acceptable in
                // display text at the truncation edge.
                // Removed-side lines of modified files are served too;
                // mask credential shapes before they reach the model,
                // matching the all-pattern publication redactor.
                let mut text = redact_all_credential_patterns(&String::from_utf8_lossy(window));
                if truncated {
                    text.push_str("\n[diff truncated at 256 KiB]");
                }
                ToolResult {
                    text,
                    truncated,
                    withheld: false,
                    served_span: None,
                    past_eof: false,
                }
            }
        };
        self.cache_put(key, &result);
        Ok(result)
    }
}

struct ReadWindow<'a> {
    lines: Vec<&'a str>,
    total_lines: u32,
    byte_capped: bool,
    line_capped: bool,
}

fn collect_read_window(text: &str, start: u32, end_line: Option<u32>) -> ReadWindow<'_> {
    let mut lines = Vec::new();
    let mut total_lines = 0u32;
    let mut window_bytes = 0usize;
    let mut byte_capped = false;
    let mut line_capped = false;
    for line in source_lines(text) {
        total_lines = total_lines.saturating_add(1);
        let in_range = total_lines >= start && end_line.is_none_or(|end| total_lines <= end);
        if !in_range {
            continue;
        }
        if byte_capped || line_capped {
            continue;
        }
        if lines.len() >= MAX_READ_FILE_LINES {
            line_capped = true;
            continue;
        }
        let add = line.len().saturating_add(1);
        if window_bytes.saturating_add(add) > MAX_READ_FILE_BYTES {
            if lines.is_empty() {
                // First in-range line exceeds the cap: serve a
                // UTF-8-safe prefix rather than overshooting.
                let mut cut = MAX_READ_FILE_BYTES.min(line.len());
                while cut > 0 && !line.is_char_boundary(cut) {
                    cut -= 1;
                }
                lines.push(&line[..cut]);
                window_bytes = window_bytes.saturating_add(cut);
            }
            byte_capped = true;
            continue;
        }
        lines.push(line);
        window_bytes = window_bytes.saturating_add(add);
    }
    ReadWindow {
        lines,
        total_lines,
        byte_capped,
        line_capped,
    }
}

fn render_read_window(window: &ReadWindow<'_>, start: u32, ranged: bool) -> ToolResult {
    // Blob text is already redacted; number the sliced window.
    let mut numbered = String::new();
    for (idx, line) in window.lines.iter().enumerate() {
        numbered.push_str(&format!("{:>6}| {line}\n", start as usize + idx));
    }
    let last_served = if window.lines.is_empty() {
        start.saturating_sub(1)
    } else {
        start.saturating_add(window.lines.len() as u32 - 1)
    };
    let truncated = window.byte_capped || window.line_capped;
    let show_bounds = truncated || ranged || last_served < window.total_lines || start > 1;
    if show_bounds && !window.lines.is_empty() {
        let mut footer = format!(
            "[showing lines {start}-{last_served} of {}",
            window.total_lines
        );
        if last_served < window.total_lines {
            footer.push_str(&format!(
                "; next start_line: {}",
                last_served.saturating_add(1)
            ));
        }
        footer.push_str("]\n");
        numbered.push_str(&footer);
    }
    let marker = match (window.byte_capped, window.line_capped) {
        (true, true) => Some("[truncated at 64 KiB and 400 lines]\n"),
        (true, false) => Some("[truncated at 64 KiB]\n"),
        (false, true) => Some("[truncated at 400 lines]\n"),
        (false, false) => None,
    };
    if let Some(marker) = marker {
        numbered.push_str(marker);
    }
    ToolResult {
        text: numbered,
        truncated,
        withheld: false,
        served_span: if window.lines.is_empty() {
            None
        } else {
            Some((start, last_served))
        },
        past_eof: false,
    }
}

/// Source lines: `split('\n')` plus optional CR strip. A
/// terminating newline does not add a phantom empty line
/// (`"a\nb\n"` is two lines). Empty input is zero lines.
fn source_lines(text: &str) -> impl Iterator<Item = &str> {
    let is_empty = text.is_empty();
    let skip_trailing_empty = text.ends_with('\n');
    let mut parts = text
        .split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
        .peekable();
    std::iter::from_fn(move || {
        if is_empty {
            return None;
        }
        let line = parts.next()?;
        if skip_trailing_empty && parts.peek().is_none() && line.is_empty() {
            return None;
        }
        Some(line)
    })
}

fn is_secret_search_prefix(prefix: &str) -> bool {
    if is_secret_path(prefix) {
        return true;
    }
    let lower = prefix.replace('\\', "/").to_lowercase();
    lower
        .split('/')
        .any(|component| SECRET_SEARCH_DIRS.contains(&component))
}
