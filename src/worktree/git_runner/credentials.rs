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
    use std::os::unix::fs::DirBuilderExt;
    const MAX_NAME_ATTEMPTS: usize = 16;
    let parent = root.join("cred-tmp");
    std::fs::DirBuilder::new()
        .mode(0o700)
        .recursive(true)
        .create(&parent)
        .ok()?;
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
