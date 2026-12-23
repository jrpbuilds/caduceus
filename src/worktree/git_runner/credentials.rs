use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;

/// How an invocation gets its credential: seeded PAT, fresh
/// provider token, or explicitly none (`Denied`: fail-closed
/// under App auth when no token resolved for the repo).
pub(crate) enum InvocationCredential<'a> {
    Seeded,
    #[cfg(unix)]
    Provided {
        token: &'a str,
        username: &'a str,
    },
    Denied,
}

/// Per-invocation daemon-private cred dir under *root*
/// (`<state_dir>/cred-tmp/<ulid>/`, 0700 at both levels):
/// token/helper files never land in the shared temp dir,
/// where other local users could observe or race them. The
/// ULID name is not derivable from run inputs; collisions
/// retry (bounded). `None` on failure (no broker installed;
/// git then fails loudly under prompt suppression).
#[cfg(unix)]
pub(crate) fn create_cred_tmp_dir(root: &Path) -> Option<PathBuf> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};
    const MAX_NAME_ATTEMPTS: usize = 16;
    let parent = root.join("cred-tmp");
    // Same parent trust rule `reap_stale_cred_tmp` applies
    // below: a pre-existing parent must be a real owner-only
    // directory — never a symlink (`symlink_metadata` does
    // not follow, so a link reports `is_symlink`, not
    // `is_dir`) and never group/other-accessible. Helper
    // runners root `state_dir` at the shared `/tmp`, where a
    // local user could pre-plant the parent to redirect
    // credential files. Fail closed (`None`: no broker
    // installed, git fails loudly) rather than create under
    // an untrusted parent; re-validate after creation so a
    // parent planted between the check and the create is
    // still refused before any credential file lands.
    fn parent_trusted(parent: &Path) -> bool {
        match std::fs::symlink_metadata(parent) {
            Ok(md) => md.file_type().is_dir() && md.mode() & 0o077 == 0,
            Err(_) => false,
        }
    }
    match std::fs::symlink_metadata(&parent) {
        Ok(_) => {
            if !parent_trusted(&parent) {
                return None;
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            std::fs::DirBuilder::new()
                .mode(0o700)
                .recursive(true)
                .create(&parent)
                .ok()?;
            if !parent_trusted(&parent) {
                return None;
            }
        }
        Err(_) => return None,
    }
    for _ in 0..MAX_NAME_ATTEMPTS {
        let dir = parent.join(ulid::Ulid::generate().to_string());
        match std::fs::DirBuilder::new().mode(0o700).create(&dir) {
            Ok(()) => return Some(dir),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(_) => return None,
        }
    }
    None
}

/// Test seam (house `*_for_tests` pattern): entry to
/// `create_cred_tmp_dir` so pins can seed pre-planted
/// parent shapes without a full `GitRunner`.
#[cfg(unix)]
#[doc(hidden)]
pub fn create_cred_tmp_dir_for_tests(root: &Path) -> Option<PathBuf> {
    create_cred_tmp_dir(root)
}

/// Reap stale per-invocation credential dirs under
/// `<root>/cred-tmp/` left by invocations whose process died
/// before `CredentialFiles::drop` could run (#834). Only
/// subdirectories whose name parses as a ULID (i.e. created by
/// `create_cred_tmp_dir`) and whose mtime is older than
/// `max_age` are removed; foreign entries — non-ULID names,
/// regular files, symlinks (file-type checks never follow) —
/// are untouched. A missing `cred-tmp` parent is a no-op, as
/// is an untrusted one: the parent must be a real owner-only
/// directory (`create_cred_tmp_dir` makes 0700), never a
/// symlink or a group/other-accessible dir — helper runners
/// root `state_dir` at the shared `/tmp`, where a local user
/// could pre-plant the parent path. Returns the number of
/// dirs reaped (one log event when > 0).
#[cfg(unix)]
pub(crate) fn reap_stale_cred_tmp(root: &Path, max_age: std::time::Duration) -> usize {
    use std::os::unix::fs::MetadataExt;

    let parent = root.join("cred-tmp");
    let Ok(parent_md) = std::fs::symlink_metadata(&parent) else {
        return 0;
    };
    if !parent_md.file_type().is_dir() || parent_md.mode() & 0o077 != 0 {
        return 0;
    }
    let Ok(entries) = std::fs::read_dir(&parent) else {
        return 0;
    };
    let mut reaped = 0usize;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if ulid::Ulid::from_string(name).is_err() {
            continue;
        }
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if !file_type.is_dir() {
            continue;
        }
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        let Ok(modified) = metadata.modified() else {
            continue;
        };
        let Ok(age) = modified.elapsed() else {
            continue;
        };
        if age > max_age && std::fs::remove_dir_all(entry.path()).is_ok() {
            reaped += 1;
        }
    }
    if reaped > 0 {
        tracing::warn!(
            event = "cred_tmp_reaped",
            count = reaped,
            "reaped stale credential temp dirs from killed invocations"
        );
    }
    reaped
}

/// Test seam (house `*_for_tests` pattern): threshold-
/// parameterised entry to the stale-dir reaper so pins never
/// need mtime backdating.
#[cfg(unix)]
#[doc(hidden)]
pub fn reap_stale_cred_tmp_for_tests(root: &Path, max_age: std::time::Duration) -> usize {
    reap_stale_cred_tmp(root, max_age)
}

/// Write `token` to a fresh 0600 file in the cred dir; the
/// helper reads it and the caller deletes it after child exit.
/// A file, not an inherited pipe fd: the helper runs under
/// `/bin/sh`, and dash closes inherited fds >= 10 at startup,
/// breaking fd delivery in long-lived processes. A file is
/// also replayable across repeated fills, unlike a pipe.
#[cfg(unix)]
pub(crate) fn write_token_file(token: &str, dir: &Path) -> Option<PathBuf> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    use std::sync::atomic::AtomicU64;
    static TOKEN_COUNTER: AtomicU64 = AtomicU64::new(0);
    let path = dir.join(format!(
        "caduceus-credtoken-{}-{}",
        std::process::id(),
        TOKEN_COUNTER.fetch_add(1, Ordering::SeqCst)
    ));
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)
        .ok()?;
    file.write_all(token.as_bytes()).ok()?;
    file.write_all(b"\n").ok()?;
    Some(path)
}

/// Best-effort delete of credential files after child exit: a
/// leftover in the private cred dir is inert; the token must not linger.
fn cleanup_credential_files(paths: &[PathBuf]) {
    for path in paths {
        let _ = std::fs::remove_file(path);
    }
}

/// RAII guard: deletes credential files (then their dir) on
/// drop, including when the runner future is dropped mid-await
/// (task abort), where post-await cleanup would never run.
pub(crate) struct CredentialFiles {
    pub(crate) files: Vec<PathBuf>,
    pub(crate) dir: Option<PathBuf>,
}

impl CredentialFiles {
    pub(crate) fn empty() -> Self {
        Self {
            files: Vec::new(),
            dir: None,
        }
    }
}

impl Drop for CredentialFiles {
    fn drop(&mut self) {
        cleanup_credential_files(&self.files);
        if let Some(dir) = &self.dir {
            // Unconditional: the dir holds only this invocation's
            // files; a partial write must not leak it via ENOTEMPTY.
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

/// Credential-helper script in the cred dir: implements git's
/// helper protocol (`get` → `username=`/`password=`), reading
/// the token from `token_path` (the askpass shape would feed
/// each line back as a prompt answer; git parses only this
/// protocol). `None` on write failure or unusable
/// username/path (no broker; git fails loudly).
#[cfg(unix)]
pub(crate) fn write_credential_helper(
    token_path: &Path,
    username: &str,
    dir: &Path,
) -> Option<PathBuf> {
    use std::io::Write;
    use std::sync::atomic::AtomicU64;
    if username.is_empty()
        || !username
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
    {
        return None;
    }
    let token_path = token_path.to_str()?;
    if token_path.contains('\'') || token_path.contains('\n') {
        return None;
    }
    static HELPER_COUNTER: AtomicU64 = AtomicU64::new(0);
    let helper_path = dir.join(format!(
        "caduceus-credhelper-{}-{}",
        std::process::id(),
        HELPER_COUNTER.fetch_add(1, Ordering::SeqCst)
    ));
    let script = format!(
        "#!/bin/sh\n[ \"$1\" = get ] || exit 0\nread -r token < '{token_path}'\nprintf 'username={username}\\npassword=%s\\n' \"$token\"\n"
    );
    // create_new + restrictive mode: a predictable path must
    // never follow a pre-planted symlink.
    use std::os::unix::fs::OpenOptionsExt;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o700)
        .open(&helper_path)
        .ok()?;
    file.write_all(script.as_bytes()).ok()?;
    drop(file);
    Some(helper_path)
}
