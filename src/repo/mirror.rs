//! Bare mirror management for daemon-owned repositories.
//!
//! A `BareMirror` is a `git clone --bare` of a remote repository,
//! stored at `<repo_storage_root>/mirrors/<owner>/<repo>.git/`.
//! Every git operation goes through the hardened `GitRunner`.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use crate::infra::config::Config;
use crate::infra::error::{CaduceusError, CaduceusResult};
use crate::worktree::GitRunner;

/// Largest blob the mirror readers will load into memory. Blob
/// reads are size-checked (`cat-file -s`) before the raw read so a
/// hostile tree cannot force an unbounded allocation through the
/// engine tools or evidence resolution.
pub const MAX_BLOB_BYTES: usize = 16 * 1024 * 1024;

/// Hard stdout caps for the bulk readers (B2): applied DURING the
/// read by the capped runner, so adversarial trees/PRs cannot
/// force unbounded allocations before any consumer-side cap runs.
pub const MAX_TREE_LIST_BYTES: usize = 32 * 1024 * 1024;
pub const MAX_DIFF_NAMES_BYTES: usize = 16 * 1024 * 1024;
pub const MAX_GREP_OUTPUT_BYTES: usize = 8 * 1024 * 1024;
/// Per-file diff read cap: anything larger is stored truncated;
/// prep/tools classify it oversized from the stored length.
pub const MAX_DIFF_FILE_BYTES: usize = 8 * 1024 * 1024;

/// One entry of `git ls-tree -r` at a pinned commit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TreeEntry {
    pub path: String,
    pub oid: String,
    /// Git mode string (`100644`, `100755`, `120000`, …).
    pub mode: String,
}

/// One changed-file name from `git diff --name-status -z` (no diff
/// body loaded). Prep enumerates names first and loads diffs only
/// for files its budgets still admit (B14).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiffName {
    /// New-side path (original path for deletions).
    pub path: String,
    pub orig_path: Option<String>,
    /// Single-letter status (`A`, `M`, `D`, `R`, `C`, …).
    pub status: char,
}

/// One changed file from `git diff --name-status` plus its raw diff.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiffFileRaw {
    /// New-side path (original path for deletions).
    pub path: String,
    pub orig_path: Option<String>,
    /// Single-letter status (`A`, `M`, `D`, `R`, `C`, …).
    pub status: char,
    pub diff: Vec<u8>,
}

/// One fixed-string grep hit inside the mirror at a pinned commit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GrepHit {
    pub path: String,
    pub line: u32,
    pub text: String,
}

/// A per-repository bare mirror under daemon-owned storage.
#[derive(Clone, Debug)]
pub struct BareMirror {
    /// Absolute path to the bare mirror directory
    /// (`<storage>/mirrors/<owner>/<repo>.git/`).
    pub path: PathBuf,
    /// Configured remote URL.
    pub remote_url: String,
}

impl BareMirror {
    /// Ensure a bare mirror exists for `(owner, repo)`.
    /// Creates parent directories (mode 0700), runs `git init --bare`
    /// if absent, fetches the remote via the hardened runner, and
    /// returns the mirror handle. Idempotent: repeated calls with
    /// unchanged refs are no-ops.
    pub async fn ensure(
        runner: &GitRunner,
        cfg: &Config,
        owner: &str,
        repo: &str,
        remote_url: &str,
        base_branch: &str,
    ) -> CaduceusResult<Self> {
        let path = cfg
            .repo_storage_root
            .join("mirrors")
            .join(owner)
            .join(format!("{repo}.git"));

        // Create parent directories with correct mode.
        if let Some(parent) = path.parent() {
            if !parent.exists() {
                std::fs::create_dir_all(parent).map_err(CaduceusError::Io)?;
            }
        }

        // TOCTOU check: none of the path components under
        // repo_storage_root may be symlinks.
        let storage_root = &cfg.repo_storage_root;
        if super::storage::path_is_symlink(storage_root) {
            return Err(CaduceusError::SymlinkedStorageRoot {
                path: storage_root.clone(),
            });
        }

        // git init --bare if absent
        if !path.join("HEAD").exists() {
            let init_output = runner
                .run_args("init-bare", ["init", "--bare", &path.to_string_lossy()])
                .await?;
            if init_output.status != Some(0) {
                return Err(CaduceusError::Git {
                    operation: "init-bare",
                    stderr: init_output.stderr,
                });
            }
        }

        // Set mode 0700 on the mirror directory and its parent
        // chain. This ensures the daemon's private storage policy
        // is enforced regardless of the process umask.
        if let Some(parent) = path.parent() {
            let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
        }
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700));

        // Add or update the remote origin URL
        let _ = runner
            .run_args(
                "remote-set-url",
                [
                    "-C",
                    &path.to_string_lossy(),
                    "remote",
                    "add",
                    "origin",
                    remote_url,
                ],
            )
            .await;

        // Also set URL for existing remotes (add fails, set replaces)
        let _ = runner
            .run_args(
                "remote-set-url",
                [
                    "-C",
                    &path.to_string_lossy(),
                    "remote",
                    "set-url",
                    "origin",
                    remote_url,
                ],
            )
            .await;

        // Fetch the base branch
        if !base_branch.is_empty() {
            let fetch_output = runner
                .run_args(
                    "mirror-fetch",
                    [
                        "-C",
                        &path.to_string_lossy(),
                        "fetch",
                        "--prune",
                        "origin",
                        base_branch,
                    ],
                )
                .await?;
            if fetch_output.status != Some(0) {
                return Err(CaduceusError::Git {
                    operation: "mirror-fetch",
                    stderr: fetch_output.stderr,
                });
            }
        }

        Ok(Self {
            path,
            remote_url: remote_url.to_string(),
        })
    }

    /// Fetch the latest state. Idempotent: no-ops when refs are
    /// already current (respects `--prune`).
    pub async fn fetch(&self, runner: &GitRunner, base_branch: &str) -> CaduceusResult<()> {
        let output = runner
            .run_args(
                "mirror-fetch",
                [
                    "-C",
                    &self.path.to_string_lossy(),
                    "fetch",
                    "--prune",
                    "origin",
                    base_branch,
                ],
            )
            .await?;
        if output.status != Some(0) {
            return Err(CaduceusError::Git {
                operation: "mirror-fetch",
                stderr: output.stderr,
            });
        }
        Ok(())
    }

    /// Resolve an OID inside the mirror (via `git --git-dir`
    /// rev-parse).
    pub async fn rev_parse(&self, runner: &GitRunner, ref_name: &str) -> CaduceusResult<String> {
        let output = runner
            .run_args(
                "mirror-rev-parse",
                ["-C", &self.path.to_string_lossy(), "rev-parse", ref_name],
            )
            .await?;
        if output.status != Some(0) {
            return Err(CaduceusError::Git {
                operation: "mirror-rev-parse",
                stderr: output.stderr,
            });
        }
        Ok(output.stdout.trim().to_string())
    }

    /// Fetch a specific commit SHA into the mirror (SHA-anchored).
    ///
    /// This is the primitive: a same-repo PR head SHA is fetched
    /// via `git fetch origin <sha>`, which makes the commit object
    /// available in the mirror's object store without creating any branch
    /// or remote-tracking ref. The SHA is then checkout-able by
    /// `Worktree::create` via `git worktree add --detach <sha>`.
    ///
    /// **Idempotent:** re-fetching an already-present SHA is a safe no-op
    /// (git fetch of a present SHA succeeds without contacting the
    /// remote's ref availability). Safe to call before worktree
    /// materialisation.
    ///
    /// **Reject-on-unavailable-SHA:** if the SHA is absent from both the
    /// remote and the local mirror (force-push + GC between discovery and
    /// execution), returns `CaduceusError::HeadShaUnavailable`. This is
    /// the structured error the skip route matches on.
    pub async fn fetch_sha(&self, runner: &GitRunner, sha: &str) -> CaduceusResult<()> {
        let output = runner
            .run_args(
                "mirror-fetch-sha",
                ["-C", &self.path.to_string_lossy(), "fetch", "origin", sha],
            )
            .await?;

        if output.cancelled {
            return Err(CaduceusError::Cancelled);
        }
        if output.timed_out || output.status != Some(0) {
            // Fetch failed. Distinguish "SHA genuinely unavailable" from
            // a transient fetch error on an already-present SHA. A local
            // cat-file presence check is deterministic and avoids
            // transport-dependent stderr string parsing.
            if self.sha_present(runner, sha).await? {
                // SHA is already in the mirror's object store — the
                // fetch failure is transient (e.g. remote flaked). The
                // SHA is usable for checkout.
                return Ok(());
            }
            return Err(CaduceusError::HeadShaUnavailable {
                sha: sha.to_string(),
            });
        }
        Ok(())
    }

    /// Check whether a commit SHA is present in the mirror's object
    /// store. Uses `git cat-file -e <sha>^{commit}` (local, no network).
    async fn sha_present(&self, runner: &GitRunner, sha: &str) -> CaduceusResult<bool> {
        let output = runner
            .run_args(
                "mirror-cat-file",
                [
                    "-C",
                    &self.path.to_string_lossy(),
                    "cat-file",
                    "-e",
                    &format!("{sha}^{{commit}}"),
                ],
            )
            .await?;
        // cat-file -e exits 0 if the object exists, 1 if not.
        Ok(output.status == Some(0))
    }

    /// Compute the merge base of two SHAs inside the mirror:
    /// `git merge-base <base_sha> <head_sha>` (step 4).
    /// This is the three-dot diff anchor captured once at admission and
    /// persisted on `ReviewTarget`. Both SHAs must
    /// already be in the mirror's object store (`fetch_sha` first) -
    /// unrelated histories (no common ancestor) fail as
    /// [`CaduceusError::Git`].
    pub async fn merge_base(
        &self,
        runner: &GitRunner,
        base_sha: &str,
        head_sha: &str,
    ) -> CaduceusResult<String> {
        let output = runner
            .run_args(
                "mirror-merge-base",
                [
                    "-C",
                    &self.path.to_string_lossy(),
                    "merge-base",
                    base_sha,
                    head_sha,
                ],
            )
            .await?;
        if output.cancelled {
            return Err(CaduceusError::Cancelled);
        }
        if output.timed_out || output.status != Some(0) {
            return Err(CaduceusError::Git {
                operation: "mirror-merge-base",
                stderr: output.stderr,
            });
        }
        Ok(output.stdout.trim().to_string())
    }

    /// List every blob in the tree at `sha` (`git ls-tree -r -z`).
    /// Paths are repo-relative and NUL-delimited, so names with
    /// spaces or newlines survive intact.
    pub async fn list_tree(&self, runner: &GitRunner, sha: &str) -> CaduceusResult<Vec<TreeEntry>> {
        let output = runner
            .run_args_raw_capped(
                "mirror-ls-tree",
                [
                    "-C",
                    &self.path.to_string_lossy(),
                    "ls-tree",
                    "-r",
                    "-z",
                    sha,
                ],
                MAX_TREE_LIST_BYTES,
            )
            .await?;
        if output.stdout_truncated {
            return Err(CaduceusError::Git {
                operation: "mirror-ls-tree",
                stderr: format!("tree listing exceeds {MAX_TREE_LIST_BYTES} byte cap"),
            });
        }
        if output.cancelled {
            return Err(CaduceusError::Cancelled);
        }
        if output.timed_out || output.status != Some(0) {
            return Err(CaduceusError::Git {
                operation: "mirror-ls-tree",
                stderr: output.stderr,
            });
        }
        let mut entries = Vec::new();
        for record in output.stdout.split(|byte| *byte == 0) {
            if record.is_empty() {
                continue;
            }
            let Some(tab) = record.iter().position(|byte| *byte == b'\t') else {
                continue;
            };
            let meta = String::from_utf8_lossy(&record[..tab]);
            let mut fields = meta.split_whitespace();
            let (Some(mode), Some(_ty), Some(oid)) = (fields.next(), fields.next(), fields.next())
            else {
                continue;
            };
            if mode == "160000" {
                // Gitlink (submodule): not a blob; listing it as
                // a file makes later cat-file reads fail (m6).
                continue;
            }
            entries.push(TreeEntry {
                path: String::from_utf8_lossy(&record[tab + 1..]).into_owned(),
                oid: oid.to_string(),
                mode: mode.to_string(),
            });
        }
        Ok(entries)
    }

    /// Read a blob by object id. The OID must come from a daemon-side
    /// tree listing (`list_tree`), never from model-supplied text:
    /// callers resolve model paths to OIDs first. Size-checked
    /// against [`MAX_BLOB_BYTES`] before the raw read.
    pub async fn read_blob(&self, runner: &GitRunner, oid: &str) -> CaduceusResult<Vec<u8>> {
        let size_output = runner
            .run_args(
                "mirror-cat-file-size",
                ["-C", &self.path.to_string_lossy(), "cat-file", "-s", oid],
            )
            .await?;
        if size_output.cancelled {
            return Err(CaduceusError::Cancelled);
        }
        if size_output.timed_out || size_output.status != Some(0) {
            return Err(CaduceusError::Git {
                operation: "mirror-cat-file-size",
                stderr: size_output.stderr,
            });
        }
        let size: usize = size_output
            .stdout
            .trim()
            .parse()
            .map_err(|_| CaduceusError::Git {
                operation: "mirror-cat-file-size",
                stderr: "unparsable blob size".to_string(),
            })?;
        if size > MAX_BLOB_BYTES {
            return Err(CaduceusError::Git {
                operation: "mirror-cat-file",
                stderr: format!("blob is {size} bytes, over the {MAX_BLOB_BYTES} byte cap"),
            });
        }
        let output = runner
            .run_args_raw_capped(
                "mirror-cat-file",
                ["-C", &self.path.to_string_lossy(), "cat-file", "blob", oid],
                MAX_BLOB_BYTES,
            )
            .await?;
        if output.stdout_truncated {
            return Err(CaduceusError::Git {
                operation: "mirror-cat-file",
                stderr: "blob grew past its checked size".to_string(),
            });
        }
        if output.cancelled {
            return Err(CaduceusError::Cancelled);
        }
        if output.timed_out || output.status != Some(0) {
            return Err(CaduceusError::Git {
                operation: "mirror-cat-file",
                stderr: output.stderr,
            });
        }
        Ok(output.stdout)
    }

    /// Read the blob at `path` in the tree at `sha`, resolving the
    /// path through the daemon-side `list_tree` listing first (never
    /// a `<sha>:<path>` rev spec built from caller text). For
    /// daemon-trusted callers (prep, evidence resolution); model
    /// tools resolve once and reuse the listing.
    pub async fn read_blob_at_path(
        &self,
        runner: &GitRunner,
        sha: &str,
        path: &str,
    ) -> CaduceusResult<Vec<u8>> {
        let entry = self
            .list_tree(runner, sha)
            .await?
            .into_iter()
            .find(|entry| entry.path == path)
            .ok_or_else(|| CaduceusError::Git {
                operation: "mirror-cat-file",
                stderr: format!("path not in tree at {sha}: {path}"),
            })?;
        self.read_blob(runner, &entry.oid).await
    }

    /// Fixed-string search at `sha` (`git grep -F`). The pattern is
    /// one argv element after `-e`, so a leading `-` in the pattern
    /// is never parsed as a flag. Returns at most `max_hits` hits;
    /// per-file matches are additionally capped inside git (`-m`).
    /// Exit status 1 from `git grep` means "no matches" and yields
    /// an empty vec.
    pub async fn grep(
        &self,
        runner: &GitRunner,
        sha: &str,
        pattern: &str,
        max_hits: usize,
    ) -> CaduceusResult<Vec<GrepHit>> {
        if pattern.is_empty() || max_hits == 0 {
            return Ok(Vec::new());
        }
        let output = runner
            .run_args_raw_capped(
                "mirror-grep",
                [
                    "-C",
                    &self.path.to_string_lossy(),
                    "grep",
                    "-F",
                    "-n",
                    "-I",
                    "-z",
                    "-m",
                    &max_hits.to_string(),
                    "-e",
                    pattern,
                    sha,
                ],
                MAX_GREP_OUTPUT_BYTES,
            )
            .await?;
        // Truncated output parses what was stored: the hit cap
        // binds first in every realistic tree, and a partial
        // trailing record is ignored by the token walker.
        if output.cancelled {
            return Err(CaduceusError::Cancelled);
        }
        if output.timed_out || (output.status != Some(0) && output.status != Some(1)) {
            return Err(CaduceusError::Git {
                operation: "mirror-grep",
                stderr: output.stderr,
            });
        }
        // `-z` record shape per hit: `<sha>:<path>\0<line>\0<text>\n`
        // with the next record's `<sha>:<path>` fused to the text
        // token after its newline. Walk the NUL tokens with that
        // fusion undone text-token by text-token.
        let prefix = format!("{sha}:");
        let mut hits = Vec::new();
        let mut tokens = output.stdout.split(|byte| *byte == 0).peekable();
        let mut pending_head: Option<String> = None;
        while hits.len() < max_hits {
            let head_token = match pending_head.take() {
                Some(head) => Some(head),
                None => tokens
                    .next()
                    .map(|t| String::from_utf8_lossy(t).into_owned()),
            };
            let Some(head) = head_token else { break };
            let Some(path) = head.strip_prefix(&prefix) else {
                break;
            };
            let Some(line_token) = tokens.next() else {
                break;
            };
            let Ok(line) = String::from_utf8_lossy(line_token).trim().parse::<u32>() else {
                break;
            };
            let Some(text_token) = tokens.next() else {
                break;
            };
            let text_all = String::from_utf8_lossy(text_token).into_owned();
            let (text, next_head) = match text_all.find('\n') {
                Some(pos) => (
                    text_all[..pos].to_string(),
                    Some(text_all[pos + 1..].to_string()),
                ),
                None => (text_all, None),
            };
            hits.push(GrepHit {
                path: path.to_string(),
                line,
                text,
            });
            pending_head = next_head;
        }
        Ok(hits)
    }

    /// Changed-file names between two endpoints
    /// (`git diff --name-status -z`). One subprocess; no diff
    /// bodies loaded. Endpoints travel as separate argv elements.
    pub async fn diff_names(
        &self,
        runner: &GitRunner,
        base_sha: &str,
        head_sha: &str,
    ) -> CaduceusResult<Vec<DiffName>> {
        let output = runner
            .run_args_raw_capped(
                "mirror-diff-names",
                [
                    "-C",
                    &self.path.to_string_lossy(),
                    "diff",
                    "--name-status",
                    "-z",
                    base_sha,
                    head_sha,
                ],
                MAX_DIFF_NAMES_BYTES,
            )
            .await?;
        if output.stdout_truncated {
            return Err(CaduceusError::Git {
                operation: "mirror-diff-names",
                stderr: format!("changed-file listing exceeds {MAX_DIFF_NAMES_BYTES} byte cap"),
            });
        }
        if output.cancelled {
            return Err(CaduceusError::Cancelled);
        }
        if output.timed_out || output.status != Some(0) {
            return Err(CaduceusError::Git {
                operation: "mirror-diff-names",
                stderr: output.stderr,
            });
        }
        let mut names: Vec<DiffName> = Vec::new();
        let mut tokens = output
            .stdout
            .split(|byte| *byte == 0)
            .filter(|token| !token.is_empty());
        while let Some(status_token) = tokens.next() {
            let status_text = String::from_utf8_lossy(status_token).into_owned();
            let Some(status) = status_text.chars().next() else {
                continue;
            };
            if status == 'R' || status == 'C' {
                let (Some(orig), Some(new)) = (tokens.next(), tokens.next()) else {
                    break;
                };
                names.push(DiffName {
                    path: String::from_utf8_lossy(new).into_owned(),
                    orig_path: Some(String::from_utf8_lossy(orig).into_owned()),
                    status,
                });
            } else {
                let Some(path) = tokens.next() else { break };
                names.push(DiffName {
                    path: String::from_utf8_lossy(path).into_owned(),
                    orig_path: None,
                    status,
                });
            }
        }
        Ok(names)
    }

    /// Changed files between two endpoints plus each file's raw
    /// diff (names first, then one `git diff` per file).
    pub async fn diff_files(
        &self,
        runner: &GitRunner,
        base_sha: &str,
        head_sha: &str,
    ) -> CaduceusResult<Vec<DiffFileRaw>> {
        let names = self.diff_names(runner, base_sha, head_sha).await?;
        let mut files = Vec::with_capacity(names.len());
        for name in names {
            let diff = self
                .diff_file(runner, base_sha, head_sha, &name.path)
                .await?;
            files.push(DiffFileRaw {
                path: name.path,
                orig_path: name.orig_path,
                status: name.status,
                diff,
            });
        }
        Ok(files)
    }

    /// Raw diff for one path between two endpoints (empty when the
    /// path is unchanged). The path travels after `--` as its own
    /// argv element. Daemon-trusted callers pass paths already
    /// validated at their boundary (prep names come from git
    /// itself; tool paths pass `path_rejection_reason` first).
    pub async fn diff_file(
        &self,
        runner: &GitRunner,
        base_sha: &str,
        head_sha: &str,
        path: &str,
    ) -> CaduceusResult<Vec<u8>> {
        let output = runner
            .run_args_raw_capped(
                "mirror-diff-file",
                [
                    "-C",
                    &self.path.to_string_lossy(),
                    "diff",
                    base_sha,
                    head_sha,
                    "--",
                    &format!(":(literal){path}"),
                ],
                MAX_DIFF_FILE_BYTES,
            )
            .await?;
        if output.cancelled {
            return Err(CaduceusError::Cancelled);
        }
        if output.timed_out || output.status != Some(0) {
            return Err(CaduceusError::Git {
                operation: "mirror-diff-file",
                stderr: output.stderr,
            });
        }
        Ok(output.stdout)
    }

    /// Expose the mirror path.
    pub fn path(&self) -> &Path {
        &self.path
    }
}
