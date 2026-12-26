//! Prompt-file primitives shared by the prompt builders.
//!
//! The daemon renders `<worktree>/worker-prompt.md` (the review prompt
//! builder is `src/worker/review_prompt.rs`) and the worker bridge
//! reads it generically. This module owns the pieces every builder
//! shares:
//!
//! * [`write_prompt`] — the atomic, mode-`0600` prompt-file write.
//! * [`sanitise_fences`] — the Markdown-fence neutraliser applied to
//!   every section a builder did not author, so adversarial text can
//!   never close a structural fence.
//! * [`MAX_PROMPT_BYTES`] — the encoded-prompt ceiling; exceeding it
//!   is a non-retryable diagnostic returned before the bridge launches.

use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use crate::infra::error::{CaduceusError, CaduceusResult};
use serde::{Deserialize, Serialize};

/// Maximum size of the encoded prompt file, in bytes.
pub const MAX_PROMPT_BYTES: usize = 2 * 1024 * 1024;

/// Filename the worker reads from. The daemon's finalization
/// excludes this file from the daemon-controlled commit.
pub const PROMPT_FILENAME: &str = "worker-prompt.md";

/// Atomically write *text* to `<worktree>/worker-prompt.md`.
///
/// The file is opened with `O_NOFOLLOW`, truncated, written,
/// and `fsync`ed, then renamed into place from a
/// same-directory temp file. Mode `0600`.
pub fn write_prompt(worktree: &Path, text: &str) -> CaduceusResult<PathBuf> {
    if !worktree.is_dir() {
        return Err(CaduceusError::Worker {
            context: "prompt:write",
            stderr: format!("worktree is not a directory: {}", worktree.display()),
        });
    }
    let target = worktree.join(PROMPT_FILENAME);
    // Same-directory temp file so the rename is atomic on
    // the same filesystem.
    let mut tmp = target.clone();
    let tmp_name = format!(".{}.{}.tmp", PROMPT_FILENAME, std::process::id());
    tmp.set_file_name(tmp_name);
    let mut file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&tmp)
        .map_err(|err| CaduceusError::Worker {
            context: "prompt:write",
            stderr: format!("open temp {}: {err}", tmp.display()),
        })?;
    file.write_all(text.as_bytes())
        .map_err(|err| CaduceusError::Worker {
            context: "prompt:write",
            stderr: format!("write temp {}: {err}", tmp.display()),
        })?;
    file.sync_all().map_err(|err| CaduceusError::Worker {
        context: "prompt:write",
        stderr: format!("fsync temp {}: {err}", tmp.display()),
    })?;
    drop(file);
    // Atomic rename.
    fs::rename(&tmp, &target).map_err(|err| CaduceusError::Worker {
        context: "prompt:write",
        stderr: format!("rename {} → {}: {err}", tmp.display(), target.display()),
    })?;
    // fsync the directory so the rename is durable.
    if let Ok(dir) = fs::File::open(worktree) {
        let _ = dir.sync_all();
    }
    Ok(target)
}

/// Replace every backtick run of length ≥ 3 in *s* with a tilde run of
/// length `run_len + 3` (the Markdown alternative-fence form) so a
/// malicious body cannot close our structural fences. Runs of 1-2
/// backticks survive — they cannot close a 3-backtick fence. No newline
/// is inserted after a run: text following it (a fence's info string,
/// or trailing same-line text) stays on the rewritten fence's line,
/// exactly as it followed the original run, so a language tag never
/// reads as the first line of the fenced body. (Shared with the review
/// prompt builder, which budgets on this escaped text.)
pub(crate) fn sanitise_fences(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < s.len() {
        if s[i..].starts_with("```") {
            // Count the run.
            let mut run_len = 0;
            while i + run_len < s.len() && s.as_bytes()[i + run_len] == b'`' {
                run_len += 1;
            }
            // +3 preserves relative fence lengths: a longer outer
            // fence stays longer than any inner converted fence, so
            // an inner run cannot close the outer tilde fence.
            for _ in 0..run_len + 3 {
                out.push('~');
            }
            i += run_len;
        } else {
            // Push one UTF-8 character.
            let ch = s[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

// No production caller; retained only because the integration suite's
// fixtures-compile guard (`_fixtures_compile`) pins its existence.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[serde(deny_unknown_fields)]
pub enum TicketType {
    Code,
    Investigation,
}
