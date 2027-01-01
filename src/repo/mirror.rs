//! Bare mirror management for daemon-owned repositories.
//!
//! A `BareMirror` is a `git clone --bare` of a remote repository,
//! stored at `<repo_storage_root>/mirrors/<owner>/<repo>.git/`.
//! Every git operation goes through the hardened `GitRunner`.
//!
//! Refs and object ids that reach git are validated first
//! (`ref_rejection_reason` / `sha_rejection_reason`) and separated
//! from the option parser with `--` (or `--end-of-options` where
//! `--` would start a pathspec): `git fetch` keeps parsing options
//! after the repository positional, so a `--upload-pack=<cmd>`
//! branch name would otherwise execute.

use std::collections::{HashMap, HashSet};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use tokio_util::sync::CancellationToken;

use crate::infra::config::Config;
use crate::infra::error::{CaduceusError, CaduceusResult};
use crate::review::{ref_rejection_reason, sha_rejection_reason, RepositoryId};
use crate::worktree::GitRunner;

/// Largest blob the mirror readers will load into memory. Blob
/// reads are size-checked (`cat-file -s`) before the raw read so a
/// hostile tree cannot force an unbounded allocation through the
/// engine tools or evidence resolution.
pub const MAX_BLOB_BYTES: usize = 16 * 1024 * 1024;

/// Hard stdout caps for the bulk readers: applied DURING the
/// read by the capped runner, so adversarial trees/PRs cannot
/// force unbounded allocations before any consumer-side cap runs.
pub const MAX_TREE_LIST_BYTES: usize = 32 * 1024 * 1024;
pub const MAX_DIFF_NAMES_BYTES: usize = 16 * 1024 * 1024;
pub const MAX_GREP_OUTPUT_BYTES: usize = 8 * 1024 * 1024;
/// Per-file diff read cap: anything larger is stored truncated;
/// prep/tools classify it oversized from the stored length.
pub const MAX_DIFF_FILE_BYTES: usize = 8 * 1024 * 1024;

/// Stdout cap for one batched multi-file diff read. Large enough
/// to hold many typical file diffs in one git spawn; a batch that
/// exceeds it is bisected, never served truncated.
pub const MAX_DIFF_BATCH_BYTES: usize = 16 * 1024 * 1024;
/// Maximum paths in one batched diff git invocation.
pub const MAX_DIFF_BATCH_PATHS: usize = 256;
/// Argument-byte budget for one batched diff invocation
/// (`path.len() + 16` per path); keeps argv well under ARG_MAX.
pub const MAX_DIFF_BATCH_ARG_BYTES: usize = 64 * 1024;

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
/// for files its budgets still admit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiffName {
    /// New-side path (original path for deletions).
    pub path: String,
    pub orig_path: Option<String>,
    /// Single-letter status (`A`, `M`, `D`, `R`, `C`, …).
    pub status: char,
}

/// One fixed-string grep hit inside the mirror at a pinned commit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GrepHit {
    pub path: String,
    pub line: u32,
    pub text: String,
}

/// Refuse a ref that would otherwise reach git positionally under
/// *operation*.
fn check_ref(operation: &'static str, value: &str) -> CaduceusResult<()> {
    match ref_rejection_reason(value) {
        Some(reason) => Err(CaduceusError::Git {
            operation,
            stderr: format!("rejected ref {value:?}: {reason}"),
        }),
        None => Ok(()),
    }
}

/// Refuse an object id that would otherwise reach git positionally
/// under *operation*.
fn check_sha(operation: &'static str, value: &str) -> CaduceusResult<()> {
    match sha_rejection_reason(value) {
        Some(reason) => Err(CaduceusError::Git {
            operation,
            stderr: format!("rejected sha {value:?}: {reason}"),
        }),
        None => Ok(()),
    }
}

/// A per-repository bare mirror under daemon-owned storage.
#[derive(Clone, Debug)]
pub struct BareMirror {
    /// Absolute path to the bare mirror directory
    /// (`<storage>/mirrors/<owner>/<repo>.git/`).
    pub path: PathBuf,
    /// Configured remote URL.
    pub remote_url: String,
    /// Identity of the mirrored repository. Credentialed fetches
    /// resolve their git credential for this repo (App
    /// installation routing); local-only mirrors may carry an
    /// empty identity. Private so the field set can grow
    /// without breaking struct-literal construction elsewhere;
    /// use [`BareMirror::new`].
    repository_id: RepositoryId,
}

impl BareMirror {
    /// Build a mirror handle from its parts. Local-only mirrors
    /// (no fetched remote) may pass an empty `remote_url` and
    /// an empty repository identity.
    pub fn new(path: PathBuf, remote_url: String, repository_id: RepositoryId) -> Self {
        Self {
            path,
            remote_url,
            repository_id,
        }
    }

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
        let repository_id = RepositoryId {
            owner: owner.to_string(),
            repo: repo.to_string(),
        };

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
            check_ref("mirror-fetch", base_branch)?;
            let fetch_output = runner
                .run_args_with_repo_credential(
                    "mirror-fetch",
                    [
                        "-C",
                        &path.to_string_lossy(),
                        "fetch",
                        "--prune",
                        "origin",
                        "--",
                        base_branch,
                    ],
                    &repository_id,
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
            repository_id,
        })
    }

    /// Fetch the latest state. Idempotent: no-ops when refs are
    /// already current (respects `--prune`).
    pub async fn fetch(&self, runner: &GitRunner, base_branch: &str) -> CaduceusResult<()> {
        check_ref("mirror-fetch", base_branch)?;
        let output = runner
            .run_args_with_repo_credential(
                "mirror-fetch",
                [
                    "-C",
                    &self.path.to_string_lossy(),
                    "fetch",
                    "--prune",
                    "origin",
                    "--",
                    base_branch,
                ],
                &self.repository_id,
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

    /// Resolve a ref (`origin/main`) or a full hex object id inside
    /// the mirror. `--verify --end-of-options` makes git fail closed
    /// instead of echoing an argument it cannot interpret; rev-parse
    /// has no `--` separator of its own.
    #[doc(hidden)]
    pub async fn rev_parse(&self, runner: &GitRunner, ref_name: &str) -> CaduceusResult<String> {
        if ref_rejection_reason(ref_name).is_some() && sha_rejection_reason(ref_name).is_some() {
            return Err(CaduceusError::Git {
                operation: "mirror-rev-parse",
                stderr: format!("rejected rev {ref_name:?}: not a well-formed ref or full hex sha"),
            });
        }
        let output = runner
            .run_args(
                "mirror-rev-parse",
                [
                    "-C",
                    &self.path.to_string_lossy(),
                    "rev-parse",
                    "--verify",
                    "--end-of-options",
                    ref_name,
                ],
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
        check_sha("mirror-fetch-sha", sha)?;
        let output = runner
            .run_args_with_repo_credential(
                "mirror-fetch-sha",
                [
                    "-C",
                    &self.path.to_string_lossy(),
                    "fetch",
                    "origin",
                    "--",
                    sha,
                ],
                &self.repository_id,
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
        repo_sha_present(runner, &self.path, "mirror-cat-file", sha, true).await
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
        check_sha("mirror-merge-base", base_sha)?;
        check_sha("mirror-merge-base", head_sha)?;
        repo_merge_base(
            runner,
            &self.path,
            "mirror-merge-base",
            base_sha,
            head_sha,
            true,
        )
        .await
    }

    /// List every blob in the tree at `sha` (`git ls-tree -r -z`).
    /// Paths are repo-relative and NUL-delimited, so names with
    /// spaces or newlines survive intact.
    pub async fn list_tree(&self, runner: &GitRunner, sha: &str) -> CaduceusResult<Vec<TreeEntry>> {
        Ok(self.list_tree_with_truncation(runner, sha).await?.0)
    }

    /// Like [`Self::list_tree`], plus whether the listing was
    /// truncated at its byte cap: consumers surface the partial
    /// listing instead of silently serving an incomplete tree.
    pub async fn list_tree_with_truncation(
        &self,
        runner: &GitRunner,
        sha: &str,
    ) -> CaduceusResult<(Vec<TreeEntry>, bool)> {
        check_sha("mirror-ls-tree", sha)?;
        let output = runner
            .run_args_raw_capped(
                "mirror-ls-tree",
                [
                    "-C",
                    &self.path.to_string_lossy(),
                    "ls-tree",
                    "-r",
                    "-z",
                    "--",
                    sha,
                ],
                MAX_TREE_LIST_BYTES,
            )
            .await?;
        // Degraded, not fatal: an over-cap tree
        // listing yields the parseable prefix (final partial
        // record dropped below) instead of failing the run —
        // tools simply cannot serve paths beyond the cap.
        let tree_truncated = output.stdout_truncated;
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
        let mut records: Vec<&[u8]> = output.stdout.split(|byte| *byte == 0).collect();
        if tree_truncated {
            records.pop();
        }
        for record in records {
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
                // a file makes later cat-file reads fail.
                continue;
            }
            entries.push(TreeEntry {
                path: String::from_utf8_lossy(&record[tab + 1..]).into_owned(),
                oid: oid.to_string(),
                mode: mode.to_string(),
            });
        }
        Ok((entries, tree_truncated))
    }

    /// Read a blob by object id. The OID must come from a daemon-side
    /// tree listing (`list_tree`), never from model-supplied text:
    /// callers resolve model paths to OIDs first. Size-checked
    /// against [`MAX_BLOB_BYTES`] before the raw read.
    pub async fn read_blob(&self, runner: &GitRunner, oid: &str) -> CaduceusResult<Vec<u8>> {
        check_sha("mirror-cat-file-size", oid)?;
        let size_output = runner
            .run_args(
                "mirror-cat-file-size",
                [
                    "-C",
                    &self.path.to_string_lossy(),
                    "cat-file",
                    "-s",
                    "--",
                    oid,
                ],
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
                [
                    "-C",
                    &self.path.to_string_lossy(),
                    "cat-file",
                    "blob",
                    "--",
                    oid,
                ],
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
        Ok(self
            .grep_with_truncation(runner, sha, pattern, max_hits, MAX_GREP_OUTPUT_BYTES)
            .await?
            .0)
    }

    /// Like [`Self::grep`], plus whether the grep output was
    /// truncated at `cap_bytes`: the runner drains past the cap
    /// and git still exits 0, so the stored prefix parses as a
    /// shorter, complete-looking result unless the flag is
    /// carried. When the cap cut lands mid-text, the partial
    /// trailing hit is dropped rather than served as a fragment.
    pub async fn grep_with_truncation(
        &self,
        runner: &GitRunner,
        sha: &str,
        pattern: &str,
        max_hits: usize,
        cap_bytes: usize,
    ) -> CaduceusResult<(Vec<GrepHit>, bool)> {
        self.grep_with_truncation_pathspec(runner, sha, pattern, max_hits, cap_bytes, None)
            .await
    }

    /// Like [`Self::grep_with_truncation`], optionally scoped to one
    /// `:(literal)` pathspec after `--` so the prefix cannot inject
    /// flags or glob magic. SHA stays before `--` (git grep would
    /// otherwise treat the commit as a path filter).
    pub async fn grep_with_truncation_pathspec(
        &self,
        runner: &GitRunner,
        sha: &str,
        pattern: &str,
        max_hits: usize,
        cap_bytes: usize,
        pathspec: Option<&str>,
    ) -> CaduceusResult<(Vec<GrepHit>, bool)> {
        check_sha("mirror-grep", sha)?;
        if pattern.is_empty() || max_hits == 0 {
            return Ok((Vec::new(), false));
        }
        let repo = self.path.to_string_lossy().into_owned();
        let max_hits_s = max_hits.to_string();
        let literal = pathspec.map(|spec| format!(":(literal){spec}"));
        let mut args: Vec<&str> = vec![
            "-C",
            &repo,
            "grep",
            "-F",
            "-n",
            "-I",
            "-z",
            "-m",
            &max_hits_s,
            "-e",
            pattern,
            sha,
        ];
        if let Some(literal) = literal.as_deref() {
            args.push("--");
            args.push(literal);
        }
        let output = runner
            .run_args_raw_capped("mirror-grep", args, cap_bytes)
            .await?;
        // Capture the flag before the cancelled/status checks so
        // timeouts still error rather than flag (list_tree order).
        let truncated = output.stdout_truncated;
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
        let mut last_had_newline = true;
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
                Some(pos) => {
                    last_had_newline = true;
                    (
                        text_all[..pos].to_string(),
                        Some(text_all[pos + 1..].to_string()),
                    )
                }
                None => {
                    last_had_newline = false;
                    (text_all, None)
                }
            };
            hits.push(GrepHit {
                path: path.to_string(),
                line,
                text,
            });
            pending_head = next_head;
        }
        // Byte-truncated output cut mid-text leaves a phantom
        // final hit whose text token never saw its newline; drop
        // it (list_tree/diff_names pop precedents). A clean-EOF
        // final hit without a newline is genuine and kept.
        if truncated && !last_had_newline {
            hits.pop();
        }
        Ok((hits, truncated))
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
        Ok(self
            .diff_names_with_truncation(runner, base_sha, head_sha)
            .await?
            .0)
    }

    /// Like [`Self::diff_names`], plus why the listing degraded
    /// (byte cap or unknown status): prep records the
    /// cause in its skip manifest and continues degraded
    /// instead of failing the run. Rename detection is forced
    /// with `--find-renames` so ambient gitconfig cannot turn
    /// renames into delete+add pairs.
    pub async fn diff_names_with_truncation(
        &self,
        runner: &GitRunner,
        base_sha: &str,
        head_sha: &str,
    ) -> CaduceusResult<(Vec<DiffName>, DiffListingDegradation)> {
        self.diff_names_with_truncation_capped(runner, base_sha, head_sha, MAX_DIFF_NAMES_BYTES)
            .await
    }

    /// [`Self::diff_names_with_truncation`] against an explicit
    /// stdout byte cap instead of [`MAX_DIFF_NAMES_BYTES`]: the
    /// seam that lets tests drive the truncated-listing paths
    /// (prep degraded prefix) without generating a >16 MiB
    /// listing. Production callers use the const-capped
    /// wrapper above.
    pub async fn diff_names_with_truncation_capped(
        &self,
        runner: &GitRunner,
        base_sha: &str,
        head_sha: &str,
        cap_bytes: usize,
    ) -> CaduceusResult<(Vec<DiffName>, DiffListingDegradation)> {
        check_sha("mirror-diff-names", base_sha)?;
        check_sha("mirror-diff-names", head_sha)?;
        // `--end-of-options`, not `--`: git diff reads `--` as the
        // start of the pathspec, so the two commits would silently
        // become paths and the diff would be empty.
        let output = runner
            .run_args_raw_capped(
                "mirror-diff-names",
                [
                    "-C",
                    &self.path.to_string_lossy(),
                    "diff",
                    "--find-renames",
                    "--name-status",
                    "-z",
                    "--end-of-options",
                    base_sha,
                    head_sha,
                ],
                cap_bytes,
            )
            .await?;
        let listing_truncated = output.stdout_truncated;
        if output.cancelled {
            return Err(CaduceusError::Cancelled);
        }
        if output.timed_out || output.status != Some(0) {
            return Err(CaduceusError::Git {
                operation: "mirror-diff-names",
                stderr: output.stderr,
            });
        }
        Ok(parse_diff_names_output(&output.stdout, listing_truncated))
    }

    /// Raw diff for one path between two endpoints (empty when the
    /// path is unchanged). The commits follow `--end-of-options` and
    /// the path travels after `--` as its own argv element.
    /// Daemon-trusted callers pass paths already validated at their
    /// boundary (prep names come from git itself; tool paths pass
    /// `path_rejection_reason` first).
    pub async fn diff_file(
        &self,
        runner: &GitRunner,
        base_sha: &str,
        head_sha: &str,
        path: &str,
    ) -> CaduceusResult<Vec<u8>> {
        check_sha("mirror-diff-file", base_sha)?;
        check_sha("mirror-diff-file", head_sha)?;
        let output = runner
            .run_args_raw_capped(
                "mirror-diff-file",
                [
                    "-C",
                    &self.path.to_string_lossy(),
                    "diff",
                    "--end-of-options",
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

    /// Batched raw diffs for many paths between two endpoints, one
    /// git spawn per `MAX_DIFF_BATCH_PATHS`/`MAX_DIFF_BATCH_ARG_BYTES`
    /// chunk. Returns one entry per input path, in input order;
    /// unchanged paths yield empty vecs. `--no-renames` keeps the
    /// output byte-equivalent to per-file [`Self::diff_file`] calls.
    pub async fn diff_files_batch(
        &self,
        runner: &GitRunner,
        base_sha: &str,
        head_sha: &str,
        paths: &[&str],
        cancel: Option<&CancellationToken>,
    ) -> CaduceusResult<Vec<Vec<u8>>> {
        self.diff_files_batch_capped(
            runner,
            base_sha,
            head_sha,
            paths,
            MAX_DIFF_BATCH_BYTES,
            None,
            cancel,
        )
        .await
    }

    /// [`Self::diff_files_batch`] against an explicit per-spawn
    /// stdout cap and an optional cumulative byte budget. A spawn
    /// whose stdout hits the cap is bisected (never served
    /// truncated); a chunk that fails to split falls back to
    /// per-file [`Self::diff_file`] calls. When `max_total_bytes`
    /// is reached, remaining paths yield empty vecs.
    #[allow(clippy::too_many_arguments)] // cap + budget + cancel are independent axes
    pub async fn diff_files_batch_capped(
        &self,
        runner: &GitRunner,
        base_sha: &str,
        head_sha: &str,
        paths: &[&str],
        cap_bytes: usize,
        max_total_bytes: Option<usize>,
        cancel: Option<&CancellationToken>,
    ) -> CaduceusResult<Vec<Vec<u8>>> {
        check_sha("mirror-diff-files", base_sha)?;
        check_sha("mirror-diff-files", head_sha)?;
        if paths.is_empty() {
            return Ok(Vec::new());
        }
        let mut seen: HashMap<&str, usize> = HashMap::new();
        let mut unique_paths: Vec<&str> = Vec::new();
        let mut index_map: Vec<usize> = Vec::with_capacity(paths.len());
        for path in paths {
            let idx = *seen.entry(path).or_insert_with(|| {
                unique_paths.push(path);
                unique_paths.len() - 1
            });
            index_map.push(idx);
        }
        let all_unique = unique_paths.len() == paths.len();
        let ranges = partition_diff_batch_ranges(&unique_paths);
        let mut unique_results: Vec<Vec<u8>> = vec![Vec::new(); unique_paths.len()];
        let mut accumulated_bytes: usize = 0;
        let mut work: Vec<(usize, usize)> = ranges.into_iter().rev().collect();
        while let Some((start, end)) = work.pop() {
            if cancel.is_some_and(CancellationToken::is_cancelled) {
                return Err(CaduceusError::Cancelled);
            }
            if max_total_bytes.is_some_and(|limit| accumulated_bytes >= limit) {
                break;
            }
            if end - start == 1 {
                let bytes = self
                    .diff_file(runner, base_sha, head_sha, unique_paths[start])
                    .await?;
                accumulated_bytes = accumulated_bytes.saturating_add(bytes.len());
                unique_results[start] = bytes;
                continue;
            }
            let repo = self.path.to_string_lossy().into_owned();
            let mut args: Vec<String> = vec![
                "-C".to_string(),
                repo,
                "diff".to_string(),
                "--no-renames".to_string(),
                "--end-of-options".to_string(),
                base_sha.to_string(),
                head_sha.to_string(),
                "--".to_string(),
            ];
            for path in &unique_paths[start..end] {
                args.push(format!(":(literal){path}"));
            }
            let output = runner
                .run_args_raw_capped("mirror-diff-files", &args, cap_bytes)
                .await?;
            if output.cancelled {
                return Err(CaduceusError::Cancelled);
            }
            if output.timed_out || output.status != Some(0) {
                return Err(CaduceusError::Git {
                    operation: "mirror-diff-files",
                    stderr: output.stderr,
                });
            }
            if output.stdout_truncated {
                let mid = start + (end - start) / 2;
                work.push((mid, end));
                work.push((start, mid));
                continue;
            }
            match split_multi_file_diff(&output.stdout, &unique_paths[start..end]) {
                Ok(mut map) => {
                    for (offset, path) in unique_paths[start..end].iter().enumerate() {
                        if max_total_bytes.is_some_and(|limit| accumulated_bytes >= limit) {
                            break;
                        }
                        let mut bytes = map.remove(*path).unwrap_or_default();
                        bytes.truncate(MAX_DIFF_FILE_BYTES);
                        accumulated_bytes = accumulated_bytes.saturating_add(bytes.len());
                        unique_results[start + offset] = bytes;
                    }
                }
                Err(_) => {
                    for i in start..end {
                        if cancel.is_some_and(CancellationToken::is_cancelled) {
                            return Err(CaduceusError::Cancelled);
                        }
                        if max_total_bytes.is_some_and(|limit| accumulated_bytes >= limit) {
                            break;
                        }
                        let bytes = self
                            .diff_file(runner, base_sha, head_sha, unique_paths[i])
                            .await?;
                        accumulated_bytes = accumulated_bytes.saturating_add(bytes.len());
                        unique_results[i] = bytes;
                    }
                }
            }
        }
        if all_unique {
            Ok(unique_results)
        } else {
            Ok(index_map
                .iter()
                .map(|&idx| unique_results[idx].clone())
                .collect())
        }
    }

    /// Expose the mirror path.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// Why a diff-names listing degraded: the byte cap
/// cut it, or an unknown name-status letter stopped the parse.
/// Prep records a distinct skip-manifest placeholder per cause
/// so the manifest never misstates which bound was hit.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DiffListingDegradation {
    None,
    TruncatedAtByteCap,
    UnknownStatus,
}

/// Parse `git diff --name-status -z` output into names plus a
/// degradation cause: truncated when the byte cap cut
/// the listing (`listing_truncated`), unknown-status when an
/// unknown status letter appears — parsing stops at the unknown
/// entry and the prefix names parsed so far are returned, so
/// prep records its degraded placeholder instead of silently
/// accepting a status it does not understand. Known letters
/// are git's name-status set (`A C D M R T U`); `R`/`C`
/// tokens carry a score suffix (`R100`) and two path tokens.
/// Exposed pub so synthetic-output pins can drive the parser
/// without a hostile git subprocess.
pub fn parse_diff_names_output(
    stdout: &[u8],
    listing_truncated: bool,
) -> (Vec<DiffName>, DiffListingDegradation) {
    let mut names: Vec<DiffName> = Vec::new();
    let mut degradation = if listing_truncated {
        DiffListingDegradation::TruncatedAtByteCap
    } else {
        DiffListingDegradation::None
    };
    // Truncation can cut mid-path: drop the final partial
    // record instead of minting a phantom DiffName from it.
    // When the stream ended exactly on a NUL boundary the
    // dropped tail is the empty token.
    let mut raw_tokens: Vec<&[u8]> = stdout.split(|byte| *byte == 0).collect();
    if listing_truncated {
        raw_tokens.pop();
    }
    let mut tokens = raw_tokens.into_iter().filter(|token| !token.is_empty());
    while let Some(status_token) = tokens.next() {
        let status_text = String::from_utf8_lossy(status_token).into_owned();
        let Some(status) = status_text.chars().next() else {
            continue;
        };
        if !matches!(status, 'A' | 'C' | 'D' | 'M' | 'R' | 'T' | 'U') {
            degradation = DiffListingDegradation::UnknownStatus;
            break;
        }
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
    (names, degradation)
}

/// Why a multi-file diff split failed: data before the first
/// `diff --git ` header, an unparseable header line, or a header
/// naming a path outside the expected set.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DiffSplitError {
    LeadingData,
    InvalidHeader,
    UnexpectedPath,
}

/// Split the combined stdout of one batched
/// `git diff --no-renames <base> <head> -- <paths...>` into
/// per-path diff bodies keyed by repo-relative path. Scans raw
/// bytes on `\n` boundaries only, so CRLF, trailing newlines, and
/// non-UTF-8 hunk bytes survive byte-for-byte. Paths with no
/// section (unchanged) are absent from the map. Consecutive
/// sections for the same path (typechange `T`) concatenate.
pub fn split_multi_file_diff(
    stdout: &[u8],
    expected_paths: &[&str],
) -> Result<HashMap<String, Vec<u8>>, DiffSplitError> {
    if stdout.is_empty() {
        return Ok(HashMap::new());
    }
    if !stdout.starts_with(b"diff --git ") {
        return Err(DiffSplitError::LeadingData);
    }
    let expected: HashSet<&str> = expected_paths.iter().copied().collect();
    let mut out: HashMap<String, Vec<u8>> = HashMap::new();
    let mut pos = 0;
    let mut section_start: usize = 0;
    let mut prev_path: Option<String> = None;
    while pos < stdout.len() {
        let line_end = stdout[pos..]
            .iter()
            .position(|b| *b == b'\n')
            .map(|p| pos + p + 1)
            .unwrap_or(stdout.len());
        let line = &stdout[pos..line_end];
        if line.starts_with(b"diff --git ") {
            if let Some(path) = prev_path.take() {
                out.entry(path)
                    .or_default()
                    .extend_from_slice(&stdout[section_start..pos]);
            }
            let path = parse_diff_git_header(line).ok_or(DiffSplitError::InvalidHeader)?;
            if !expected.contains(path.as_str()) {
                return Err(DiffSplitError::UnexpectedPath);
            }
            section_start = pos;
            prev_path = Some(path);
        }
        pos = line_end;
    }
    if let Some(path) = prev_path.take() {
        out.entry(path)
            .or_default()
            .extend_from_slice(&stdout[section_start..]);
    }
    Ok(out)
}

// Parse the path out of one `diff --git a/<P> b/<P>` header line.
// Handles both C-quoted (`"a/..." "b/..."`) and unquoted forms;
// under `--no-renames` both sides name the same path.
fn parse_diff_git_header(line: &[u8]) -> Option<String> {
    let line = line.strip_suffix(b"\n").unwrap_or(line);
    let rest = line.strip_prefix(b"diff --git ")?;
    if rest.starts_with(b"\"") {
        let (a_raw, after_a) = parse_c_quoted(rest)?;
        let after_space = after_a.strip_prefix(b" ")?;
        let (b_raw, after_b) = parse_c_quoted(after_space)?;
        if !after_b.is_empty() {
            return None;
        }
        let a_path = a_raw.strip_prefix(b"a/")?;
        let b_path = b_raw.strip_prefix(b"b/")?;
        if a_path != b_path || a_path.is_empty() {
            return None;
        }
        Some(String::from_utf8_lossy(a_path).into_owned())
    } else {
        if rest.len() < 7 || (rest.len() - 5) % 2 != 0 {
            return None;
        }
        let p_len = (rest.len() - 5) / 2;
        if !rest.starts_with(b"a/") {
            return None;
        }
        if rest[2 + p_len] != b' ' {
            return None;
        }
        if &rest[2 + p_len + 1..2 + p_len + 3] != b"b/" {
            return None;
        }
        if rest[2..2 + p_len] != rest[2 + p_len + 3..] {
            return None;
        }
        Some(String::from_utf8_lossy(&rest[2..2 + p_len]).into_owned())
    }
}

// Parse one C-quoted string (git's `quote.c` style) from the
// front of `input`, returning the decoded bytes and the unconsumed
// remainder. Supports `\a\b\f\n\r\t\v\\\"` and 3-digit octal
// escapes; rejects bad escapes, values > 255, and unclosed quotes.
fn parse_c_quoted(input: &[u8]) -> Option<(Vec<u8>, &[u8])> {
    if !input.starts_with(b"\"") {
        return None;
    }
    let mut result = Vec::new();
    let mut i = 1;
    while i < input.len() {
        match input[i] {
            b'\\' => {
                i += 1;
                if i >= input.len() {
                    return None;
                }
                match input[i] {
                    b'a' => result.push(0x07),
                    b'b' => result.push(0x08),
                    b'f' => result.push(0x0C),
                    b'n' => result.push(b'\n'),
                    b'r' => result.push(b'\r'),
                    b't' => result.push(b'\t'),
                    b'v' => result.push(0x0B),
                    b'\\' => result.push(b'\\'),
                    b'"' => result.push(b'"'),
                    b'0'..=b'7' => {
                        if i + 2 >= input.len() {
                            return None;
                        }
                        let d1 = input[i];
                        let d2 = input[i + 1];
                        let d3 = input[i + 2];
                        if !(b'0'..=b'7').contains(&d1)
                            || !(b'0'..=b'7').contains(&d2)
                            || !(b'0'..=b'7').contains(&d3)
                        {
                            return None;
                        }
                        let value = u16::from(d1 - b'0') * 64
                            + u16::from(d2 - b'0') * 8
                            + u16::from(d3 - b'0');
                        if value > 255 {
                            return None;
                        }
                        result.push(value as u8);
                        i += 2;
                    }
                    _ => return None,
                }
                i += 1;
            }
            b'"' => return Some((result, &input[i + 1..])),
            byte => {
                result.push(byte);
                i += 1;
            }
        }
    }
    None
}

// Partition path indices into `(start, end)` ranges bounded by
// [`MAX_DIFF_BATCH_PATHS`] and [`MAX_DIFF_BATCH_ARG_BYTES`]
// (`path.len() + 16` per path). Always admits at least one path
// per chunk so progress is guaranteed.
fn partition_diff_batch_ranges(paths: &[&str]) -> Vec<(usize, usize)> {
    let mut ranges = Vec::new();
    let mut start = 0;
    let mut arg_bytes = 0usize;
    for (i, path) in paths.iter().enumerate() {
        let path_cost = path.len().saturating_add(16);
        if i > start
            && (i - start >= MAX_DIFF_BATCH_PATHS
                || arg_bytes.saturating_add(path_cost) > MAX_DIFF_BATCH_ARG_BYTES)
        {
            ranges.push((start, i));
            start = i;
            arg_bytes = 0;
        }
        arg_bytes = arg_bytes.saturating_add(path_cost);
    }
    if start < paths.len() {
        ranges.push((start, paths.len()));
    }
    ranges
}

/// Local `git cat-file -e <sha>^{commit}` presence check.
/// *end_of_options* inserts `--` before the object argument.
pub(super) async fn repo_sha_present(
    runner: &GitRunner,
    repo_path: &Path,
    operation: &'static str,
    sha: &str,
    end_of_options: bool,
) -> CaduceusResult<bool> {
    let path = repo_path.to_string_lossy();
    let object = format!("{sha}^{{commit}}");
    let mut args = vec!["-C", path.as_ref(), "cat-file", "-e"];
    if end_of_options {
        args.push("--");
    }
    args.push(&object);
    let output = runner.run_args(operation, args).await?;
    // cat-file -e exits 0 if the object exists, 1 if not.
    Ok(output.status == Some(0))
}

/// `git merge-base <base_sha> <head_sha>` inside *repo_path*.
/// *end_of_options* inserts `--` before the two SHAs.
pub(super) async fn repo_merge_base(
    runner: &GitRunner,
    repo_path: &Path,
    operation: &'static str,
    base_sha: &str,
    head_sha: &str,
    end_of_options: bool,
) -> CaduceusResult<String> {
    let path = repo_path.to_string_lossy();
    let mut args = vec!["-C", path.as_ref(), "merge-base"];
    if end_of_options {
        args.push("--");
    }
    args.push(base_sha);
    args.push(head_sha);
    let output = runner.run_args(operation, args).await?;
    if output.cancelled {
        return Err(CaduceusError::Cancelled);
    }
    if output.timed_out || output.status != Some(0) {
        return Err(CaduceusError::Git {
            operation,
            stderr: output.stderr,
        });
    }
    Ok(output.stdout.trim().to_string())
}
