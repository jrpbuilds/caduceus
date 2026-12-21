use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;

/// How one git invocation obtains its credential:
/// the construction-time seeded PAT, a fresh per-invocation
/// provider-resolved token, or explicitly none (fail-closed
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

/// Create the per-invocation daemon-private credential
/// directory under *root* (`<state_dir>/cred-tmp/<ulid>/`,
/// mode 0700 at both levels, #786) and return its path.
/// Mirrors `oci_env_file`'s daemon-private placement: the
/// token and helper files never land in the shared temp
/// dir, where other local users could observe or race
/// them. The ULID name is not derivable from run inputs;
/// collisions retry with a fresh ULID, bounded. `None` on
/// any creation failure (the caller then installs no
/// broker and git fails loudly under prompt suppression,
/// as before).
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

/// Write `token` (plus a newline) to a fresh 0600 file in
/// the per-invocation cred dir and return its path. The
/// credential helper reads the token from this file; the
/// caller deletes it once the git child exits. A file
/// rather than an inherited pipe fd: the helper runs
/// under `/bin/sh`, and dash closes inherited fds >= 10 at
/// startup, so fd-numbered delivery breaks on Debian/Ubuntu
/// whenever the parent-side pipe lands at fd >= 10 (the norm
/// in long-lived processes). A file is also replayable across
/// repeated credential fills, unlike a one-shot pipe.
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

/// Delete per-invocation credential files (token file + helper
/// script) once the git child has exited. Best-effort: a
/// leftover file in the daemon-private cred dir is inert,
/// but the token file should not linger.
fn cleanup_credential_files(paths: &[PathBuf]) {
    for path in paths {
        let _ = std::fs::remove_file(path);
    }
}

/// RAII guard for per-invocation credential files: deletes the
/// token file and helper script on drop, including when the
/// runner future is dropped mid-await (task abort), where an
/// explicit cleanup after the await would never run and the
/// token file would leak in the cred dir. The per-invocation
/// directory itself is removed after its files (#786).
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
            // Unconditional: the per-invocation dir only ever
            // contains this invocation's broker files, and a
            // partial file from a failed write must not leak
            // the directory via ENOTEMPTY (LOW-1).
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

/// Write a credential helper script into the per-invocation
/// cred dir and return its path. The helper implements git's credential-helper
/// protocol (`get` → `username=`/`password=` lines on stdout),
/// reading the token from `token_path`. (The askpass shape —
/// echoing both lines for git to consume per prompt — feeds
/// each line back as a literal prompt answer; the helper
/// protocol is the one git parses.) Returns `None` on write
/// failure or an unusable username/path (the caller then
/// installs no broker and git fails loudly under prompt
/// suppression).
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
    // create_new + restrictive mode (mirrors write_token_file):
    // a predictable temp path must never follow a pre-planted
    // symlink to an attacker-chosen target.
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
