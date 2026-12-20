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

use serde::Serialize;
use serde_json::json;

use crate::infra::error::{CaduceusError, CaduceusResult};
use crate::llm::ToolDef;
use crate::repo::mirror::{BareMirror, TreeEntry, MAX_DIFF_NAMES_BYTES, MAX_GREP_OUTPUT_BYTES};
use crate::review::engine::prep::is_secret_path;
use crate::review::engine::static_analysis::redact_all_credential_patterns;
use crate::review::path_rejection_reason;
use crate::worktree::GitRunner;

/// `read_file` content cap in bytes (before line numbering).
pub const MAX_READ_FILE_BYTES: usize = 64 * 1024;
/// `read_file` served-line cap per call (m1).
pub const MAX_READ_FILE_LINES: usize = 400;
/// Hard cap on owned lines materialised by one `read_lines`
/// call (security S-B3 residual): counting continues past the
/// cap, allocation does not.
pub const MAX_READ_LINES_COLLECTED: usize = 512;
/// `search` hit cap per call.
pub const MAX_SEARCH_HITS: usize = 100;
/// `list_files` entry cap per call.
pub const MAX_LIST_FILES: usize = 500;
/// `file_diff` output cap in bytes.
pub const MAX_FILE_DIFF_BYTES: usize = 256 * 1024;
const MAX_SEARCH_PATTERN_BYTES: usize = 512;
const MAX_HIT_TEXT_CHARS: usize = 300;
/// Total byte bound for the shared blob cache (#748): on
/// overflow the cache flushes whole (waste-only — correctness
/// never depends on retention). Sized at 4x the largest blob
/// the mirror serves (16 MiB).
const MAX_BLOB_CACHE_BYTES: usize = 64 * 1024 * 1024;

/// One tool call's result: plain text the loop labels and
/// fence-escapes before returning it to the model, plus whether
/// any cap truncated the underlying data.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ToolResult {
    pub text: String,
    pub truncated: bool,
    /// Search only: raw hits withheld by the secret filter
    /// among the fetched window (#829 B6). Zero elsewhere.
    pub secret_filtered_hits: usize,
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
    /// New-side paths renamed FROM a secret path (M8): their
    /// diffs can carry secret bytes, so every content tool
    /// denies them (security B2).
    renamed_from_secret: std::collections::HashSet<String>,
    /// Paths deleted between merge base and head (status 'D'):
    /// prep strips their diffs entirely, so file_diff must not
    /// re-serve removed-side content through the tool (barkley
    /// review residual — egress parity with prep).
    deleted_paths: std::collections::HashSet<String>,
    /// Path -> tree index for O(1) lookup (security B3: the
    /// tree listing may hold 100k+ entries per span otherwise).
    tree_index: std::collections::HashMap<String, usize>,
    /// Tree listing hit its byte cap (M9 residual): listings
    /// served by `list_files` are a prefix of the real tree.
    tree_listing_truncated: bool,
    /// Multi-entry blob-bytes cache (#748): every lane and
    /// the verifier share this per-run instance, so repeated
    /// spans/reads on one path — interleaved with others —
    /// cost one subprocess pair per distinct path per run.
    blob_cache: BlobCache,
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
    /// truncated-listing construction path (N2) without
    /// generating a >16 MiB listing. Production callers use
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
        // Fail closed (security B2): if the rename deny-set
        // cannot be built, construction fails rather than
        // silently disarming the deny. Truncation also fails
        // closed (N2): a prefix-only deny-set would leave
        // renamed secrets beyond the cap readable.
        let (diff_name_list, listing_truncated) = mirror
            .diff_names_with_truncation_capped(&runner, merge_base, head_sha, diff_names_cap_bytes)
            .await?;
        if listing_truncated {
            // Distinct operation tag: classify_error treats this
            // deterministic-per-(base,head) failure as Terminal
            // (retry cannot succeed) while ordinary git faults
            // on the same endpoint stay Infrastructure.
            return Err(CaduceusError::Git {
                operation: "mirror-diff-names-truncated",
                stderr: "changed-file listing truncated at byte cap; renamed-secret deny-set would be incomplete"
                    .to_string(),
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
                description: "Read a text file at PR head. Line-numbered output (line|content), capped at 64 KiB / 400 lines."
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
                description: "Fixed-string search over file contents at PR head. Returns path:line:text hits, capped at 100."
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
            if let Ok(mut cache) = self.blob_cache.lock() {
                if cache.1 + bytes.len() > MAX_BLOB_CACHE_BYTES {
                    cache.0.clear();
                    cache.1 = 0;
                }
                // Concurrent duplicate fetches of one path can
                // over-count the total (last insert wins);
                // the bound only flushes earlier — waste-only.
                cache.1 += bytes.len();
                cache
                    .0
                    .insert(path.to_string(), std::sync::Arc::clone(&bytes));
            }
        }
        Ok(bytes)
    }

    /// Read a file at head, line-numbered, capped. A symlink blob
    /// yields its link text (the listing's blob is read by OID;
    /// targets are never followed).
    pub async fn read_file(&self, path: &str) -> CaduceusResult<ToolResult> {
        Self::validate_path(path)?;
        self.deny_renamed_secret(path)?;
        let key = format!("read_file\0{path}");
        if let Some(cached) = self.cache_get(&key) {
            return Ok(cached);
        }
        // Through the shared blob cache (#748): a path already
        // fetched for evidence or another lane's reads serves
        // here without a fresh subprocess. Served bytes are
        // identical either way (same pinned blob).
        let bytes = self.blob_bytes(path).await?;
        let result = if bytes.contains(&0) {
            ToolResult {
                text: format!("[binary file: {} bytes, content omitted]", bytes.len()),
                truncated: false,
                secret_filtered_hits: 0,
            }
        } else {
            let total = bytes.len();
            let window = &bytes[..total.min(MAX_READ_FILE_BYTES)];
            let raw = String::from_utf8_lossy(window);
            // m1: cap served lines as well as bytes, so many tiny
            // lines cannot inflate the numbered output unboundedly.
            let line_count = raw.lines().count();
            // Mask credential shapes before the text reaches the
            // model, matching file_diff/search: the all-pattern
            // redactor is secret-independent, so it covers OCI
            // runs (secret absent) as well as in-process ones.
            // Line-cap accounting above stays on the raw window,
            // so truncation markers are unchanged by masking.
            let text = redact_all_credential_patterns(&raw);
            let byte_capped = total > MAX_READ_FILE_BYTES;
            let line_capped = line_count > MAX_READ_FILE_LINES;
            let truncated = byte_capped || line_capped;
            let mut numbered = String::with_capacity(text.len());
            for (index, line) in text.lines().take(MAX_READ_FILE_LINES).enumerate() {
                numbered.push_str(&format!("{:>6}| {}\n", index + 1, line));
            }
            // The marker names the cap that actually binds. line_count
            // is window-based, so a file can exceed 400 lines in total
            // yet byte-cap alone.
            let marker = match (byte_capped, line_capped) {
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
                secret_filtered_hits: 0,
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
        // Binary blobs reject whole (#829 B2): lossy conversion
        // would fabricate line content (and span line numbers)
        // from bytes that were never text. The B1 read_file
        // omission marker rides the error text.
        if bytes.contains(&0) {
            return Err(ReadLinesError::BlobError(CaduceusError::Other(format!(
                "[binary file: {} bytes, content omitted]",
                bytes.len()
            ))));
        }
        // Stream lines over the byte slice (`str::lines` semantics:
        // LF, optional CR stripped, no trailing empty line) —
        // counting every line but allocating only the requested
        // range (security B3: a 16 MiB newline blob must not
        // materialise millions of owned Strings).
        let text = String::from_utf8_lossy(&bytes);
        let mut slice: Vec<String> = Vec::new();
        let mut total: u32 = 0;
        for line in text.lines() {
            total += 1;
            // Collection cap (security S-B3 residual): a
            // model-supplied end of u32::MAX must never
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
        // leak "srcfoo/..." (m5).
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
            secret_filtered_hits: 0,
        };
        self.cache_put(key, &result);
        Ok(result)
    }

    /// Fixed-string search. Hits in secret files are filtered
    /// out after the git-side cap (a `.env` match never reaches
    /// the model, and the slot it consumed is not backfilled —
    /// the cap is a budget, not a quota).
    pub async fn search(&self, pattern: &str) -> CaduceusResult<ToolResult> {
        self.search_with_grep_output_cap(pattern, MAX_GREP_OUTPUT_BYTES)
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
        let key = format!("search\0{cap_bytes}\0{pattern}");
        if let Some(cached) = self.cache_get(&key) {
            return Ok(cached);
        }
        let (raw, byte_truncated) = self
            .mirror
            .grep_with_truncation(
                &self.runner,
                &self.head_sha,
                pattern,
                MAX_SEARCH_HITS + 1,
                cap_bytes,
            )
            .await?;
        let hits_truncated = raw.len() > MAX_SEARCH_HITS;
        let fetched: Vec<_> = raw.into_iter().take(MAX_SEARCH_HITS).collect();
        // B6: hits the secret filter withholds from the fetched
        // window are counted and surfaced (field + text line);
        // the truncated flag semantics are unchanged (B5).
        let secret_filtered_hits = fetched
            .iter()
            .filter(|hit| is_secret_path(&hit.path) || self.renamed_from_secret.contains(&hit.path))
            .count();
        let visible: Vec<_> = fetched
            .into_iter()
            .filter(|hit| {
                !is_secret_path(&hit.path) && !self.renamed_from_secret.contains(&hit.path)
            })
            .collect();
        // S2b (flag-only): a visible hit longer than the serve
        // cap loses text beyond MAX_HIT_TEXT_CHARS; report that
        // instead of serving the prefix as complete.
        let long_hit = visible
            .iter()
            .any(|hit| hit.text.chars().count() > MAX_HIT_TEXT_CHARS);
        let truncated = hits_truncated || byte_truncated || long_hit;
        let mut text = String::new();
        for hit in &visible {
            let capped: String = hit.text.chars().take(MAX_HIT_TEXT_CHARS).collect();
            let line = redact_all_credential_patterns(&capped);
            text.push_str(&format!(
                "{}:{}: {}\n",
                redact_all_credential_patterns(&hit.path),
                hit.line,
                line
            ));
        }
        if secret_filtered_hits > 0 {
            text.push_str(&format!(
                "[{secret_filtered_hits} search hit(s) withheld by secret filter]\n"
            ));
        }
        let result = ToolResult {
            text,
            truncated,
            secret_filtered_hits,
        };
        self.cache_put(key, &result);
        Ok(result)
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
                secret_filtered_hits: 0,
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
                    secret_filtered_hits: 0,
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
                    secret_filtered_hits: 0,
                }
            }
        };
        self.cache_put(key, &result);
        Ok(result)
    }
}
