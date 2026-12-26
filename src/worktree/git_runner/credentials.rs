#[cfg(unix)]
use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;

#[cfg(unix)]
thread_local! {
    static FAIL_CRED_TMP_OPENAT: Cell<bool> = const { Cell::new(false) };
}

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

/// Shared parent-trust predicate (single definition for
/// creation and reaping): a pre-existing `cred-tmp` parent
/// must be a real owner-only directory — never a symlink
/// (`symlink_metadata` does not follow, so a link reports
/// `is_symlink`, not `is_dir`) and never
/// group/other-accessible. Helper runners root `state_dir`
/// at the shared `/tmp`, where a local user could pre-plant
/// the parent to redirect credential files.
#[cfg(unix)]
fn cred_tmp_parent_trusted(parent: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    match std::fs::symlink_metadata(parent) {
        Ok(md) => md.file_type().is_dir() && md.mode() & 0o077 == 0,
        Err(_) => false,
    }
}

/// Pure metadata rule for a cred-tmp parent, evaluated on
/// `fstat` data from an already-open descriptor: a directory
/// owned by the effective uid with no group/other access
/// bits. A foreign-owned 0700 directory fails here even
/// though its mode would pass — and because ownership is
/// compared against the caller's own effective uid, the
/// check stays meaningful for a root daemon too.
#[cfg(unix)]
fn cred_tmp_parent_metadata_ok(is_dir: bool, uid: u32, euid: u32, mode: u32) -> bool {
    is_dir && uid == euid && mode & 0o077 == 0
}

/// Opens `parent` with `O_NOFOLLOW` and re-validates the
/// opened descriptor: path checks alone are TOCTOU-racy (a
/// symlink swap between check and create would redirect
/// creation), so the parent is only trusted once the fd's
/// own `fstat` passes the ownership/mode rule. A swapped-in
/// symlink fails the open itself with `ELOOP`.
#[cfg(unix)]
#[allow(unsafe_code)]
fn open_validated_parent_fd(parent: &Path) -> Option<std::fs::File> {
    use std::os::fd::FromRawFd;
    use std::os::unix::ffi::OsStrExt;
    let cpath = std::ffi::CString::new(parent.as_os_str().as_bytes()).ok()?;
    // SAFETY: `cpath` is a valid NUL-terminated string for
    // the duration of the call; the flags request a
    // read-only directory descriptor without following links.
    let fd = unsafe {
        libc::open(
            cpath.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return None;
    }
    // SAFETY: `fd` is owned by us from the successful open.
    let file = unsafe { std::fs::File::from_raw_fd(fd) };
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: `st` is a valid out-parameter for `fstat` on
    // our own descriptor.
    let rc = unsafe { libc::fstat(std::os::fd::AsRawFd::as_raw_fd(&file), &mut st) };
    if rc != 0 {
        return None;
    }
    // SAFETY: `st` was fully written by the successful
    // `fstat` above; `geteuid` has no preconditions.
    let euid = unsafe { libc::geteuid() };
    if cred_tmp_parent_metadata_ok(
        st.st_mode & libc::S_IFMT == libc::S_IFDIR,
        st.st_uid,
        euid,
        // `mode_t` is `u16` on Darwin, `u32` on Linux.
        st.st_mode as u32,
    ) {
        Some(file)
    } else {
        None
    }
}

/// `mkdirat(2)` below an already-validated directory
/// descriptor: the name is resolved against the pinned
/// inode, never against the path.
#[cfg(unix)]
#[allow(unsafe_code)]
fn mkdirat_checked(dir_fd: &std::fs::File, name: &str, mode: u32) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    let cname = std::ffi::CString::new(name).map_err(|_| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "NUL in cred-tmp name")
    })?;
    // SAFETY: both pointers are valid for the call; `mode`
    // is the mkdir mode.
    let rc = unsafe { libc::mkdirat(dir_fd.as_raw_fd(), cname.as_ptr(), mode as libc::mode_t) };
    if rc == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

/// Opens a directory below a validated descriptor
/// (`O_NOFOLLOW`: a symlink swapped into the name fails).
#[cfg(unix)]
#[allow(unsafe_code)]
fn openat_dir(dir_fd: &std::fs::File, name: &str) -> Option<std::fs::File> {
    use std::os::fd::{AsRawFd, FromRawFd};
    if FAIL_CRED_TMP_OPENAT.with(Cell::get) {
        return None;
    }
    let cname = std::ffi::CString::new(name).ok()?;
    // SAFETY: both pointers are valid for the call.
    let fd = unsafe {
        libc::openat(
            dir_fd.as_raw_fd(),
            cname.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return None;
    }
    // SAFETY: `fd` is owned by us from the successful openat.
    Some(unsafe { std::fs::File::from_raw_fd(fd) })
}

/// Removes an empty directory below a validated descriptor
/// (`unlinkat` with `AT_REMOVEDIR`): the name resolves
/// against the pinned inode, never the path.
#[cfg(unix)]
#[allow(unsafe_code)]
fn unlinkat_dir_checked(dir_fd: &std::fs::File, name: &str) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    let cname = std::ffi::CString::new(name).map_err(|_| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "NUL in cred-tmp name")
    })?;
    // SAFETY: both pointers are valid for the call; the
    // `AT_REMOVEDIR` flag makes the target a directory.
    let rc = unsafe { libc::unlinkat(dir_fd.as_raw_fd(), cname.as_ptr(), libc::AT_REMOVEDIR) };
    if rc == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

/// Creates a fresh file below a validated directory
/// descriptor with `O_CREAT|O_EXCL`: either the exact file
/// we created or nothing — a predictable name can never
/// follow a pre-planted symlink entry.
#[cfg(unix)]
#[allow(unsafe_code)]
fn openat_create_new(dir_fd: &std::fs::File, name: &str, mode: u32) -> Option<std::fs::File> {
    use std::os::fd::{AsRawFd, FromRawFd};
    let cname = std::ffi::CString::new(name).ok()?;
    // SAFETY: both pointers are valid for the call; `mode`
    // applies because `O_CREAT` is set.
    let fd = unsafe {
        libc::openat(
            dir_fd.as_raw_fd(),
            cname.as_ptr(),
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            // Variadic: `mode_t` is `u16` on Darwin and rustc
            // refuses sub-`c_int` args there (E0617); `c_uint`
            // is the promoted type (`mode_t` == `c_uint` on
            // Linux, so behavior is identical).
            mode as libc::c_uint,
        )
    };
    if fd < 0 {
        return None;
    }
    // SAFETY: `fd` is owned by us from the successful openat.
    Some(unsafe { std::fs::File::from_raw_fd(fd) })
}

/// Per-invocation daemon-private cred dir under *root*
/// (`<state_dir>/cred-tmp/<ulid>/`, 0700 at both levels):
/// token/helper files never land in the shared temp dir,
/// where other local users could observe or race them. The
/// ULID name is not derivable from run inputs; collisions
/// retry (bounded). Returns the dir path plus an open
/// descriptor to the validated dir (opened through the
/// validated parent fd) so subsequent credential files are
/// created against the pinned inode, not by re-resolving
/// the path. `None` on failure (no broker installed; git
/// then fails loudly under prompt suppression).
#[cfg(unix)]
pub(crate) fn create_cred_tmp_dir(root: &Path) -> Option<(PathBuf, std::fs::File)> {
    use std::os::unix::fs::DirBuilderExt;
    const MAX_NAME_ATTEMPTS: usize = 16;
    let parent = root.join("cred-tmp");
    // Early refusal on path metadata (shared predicate),
    // then the authoritative check on the opened parent
    // descriptor below. Fail closed (`None`: no broker
    // installed, git fails loudly) rather than create under
    // an untrusted parent.
    match std::fs::symlink_metadata(&parent) {
        Ok(_) => {
            if !cred_tmp_parent_trusted(&parent) {
                return None;
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            std::fs::DirBuilder::new()
                .mode(0o700)
                .recursive(true)
                .create(&parent)
                .ok()?;
            if !cred_tmp_parent_trusted(&parent) {
                return None;
            }
        }
        Err(_) => return None,
    }
    let parent_fd = open_validated_parent_fd(&parent)?;
    for _ in 0..MAX_NAME_ATTEMPTS {
        let name = ulid::Ulid::generate().to_string();
        match mkdirat_checked(&parent_fd, &name, 0o700) {
            Ok(()) => {
                // Open through the same parent descriptor:
                // the returned fd pins the exact directory
                // just created.
                let Some(sub_fd) = openat_dir(&parent_fd, &name) else {
                    // The directory was created but cannot be
                    // opened: remove it best-effort so the
                    // failure is atomic instead of orphaning
                    // it until the stale-reap age gate.
                    let _ = unlinkat_dir_checked(&parent_fd, &name);
                    return None;
                };
                return Some((parent.join(name), sub_fd));
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(_) => return None,
        }
    }
    None
}

/// Test seam (house `*_for_tests` pattern): entry to
/// `create_cred_tmp_dir` so pins can seed pre-planted
/// parent shapes without a full `GitRunner`.
#[cfg(all(unix, feature = "test-seams"))]
#[doc(hidden)]
pub fn create_cred_tmp_dir_for_tests(root: &Path) -> Option<PathBuf> {
    create_cred_tmp_dir(root).map(|(path, _fd)| path)
}

/// Test seam: fd-returning entry so pins can prove
/// credential files anchor to the validated directory inode
/// rather than re-resolving the parent path.
#[cfg(all(unix, feature = "test-seams"))]
#[doc(hidden)]
pub fn create_cred_tmp_dir_fd_for_tests(root: &Path) -> Option<(PathBuf, std::fs::File)> {
    create_cred_tmp_dir(root)
}

/// Test seam: token write against an opened cred-dir fd.
#[cfg(all(unix, feature = "test-seams"))]
#[doc(hidden)]
pub fn write_token_file_fd_for_tests(
    token: &str,
    dir_fd: &std::fs::File,
    dir_path: &Path,
) -> Option<PathBuf> {
    write_token_file(token, dir_fd, dir_path)
}

/// Test seam: the parent-metadata trust predicate evaluated
/// on caller-supplied `(is_dir, uid, euid, mode)` so the
/// ownership leg is pinnable without a second uid.
#[cfg(all(unix, feature = "test-seams"))]
#[doc(hidden)]
pub fn cred_tmp_parent_metadata_ok_for_tests(is_dir: bool, uid: u32, euid: u32, mode: u32) -> bool {
    cred_tmp_parent_metadata_ok(is_dir, uid, euid, mode)
}

/// Test seam: `unlinkat_dir_checked` against a caller-owned
/// parent so empty vs non-empty removal is pinnable, including
/// that `AT_REMOVEDIR` is still set (an empty dir would
/// otherwise fail `EISDIR`).
#[cfg(all(unix, feature = "test-seams"))]
#[doc(hidden)]
pub fn unlinkat_dir_checked_for_tests(parent: &Path, name: &str) -> std::io::Result<()> {
    let parent_fd = open_validated_parent_fd(parent).ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "cred-tmp parent untrusted",
        )
    })?;
    unlinkat_dir_checked(&parent_fd, name)
}

/// Test seam: force the post-`mkdirat` `openat_dir` step to
/// fail so the unlinkat cleanup path is observable.
#[cfg(all(unix, feature = "test-seams"))]
#[doc(hidden)]
pub fn create_cred_tmp_dir_open_fail_for_tests(root: &Path) -> Option<PathBuf> {
    struct ResetOpenFail;
    impl Drop for ResetOpenFail {
        fn drop(&mut self) {
            FAIL_CRED_TMP_OPENAT.with(|flag| flag.set(false));
        }
    }
    FAIL_CRED_TMP_OPENAT.with(|flag| flag.set(true));
    let _reset = ResetOpenFail;
    create_cred_tmp_dir(root).map(|(path, _fd)| path)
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
    let parent = root.join("cred-tmp");
    if !cred_tmp_parent_trusted(&parent) {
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
#[cfg(all(unix, feature = "test-seams"))]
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
/// Creation goes through `dir_fd` (the validated cred dir),
/// so the file lands in that inode even if the parent path
/// was swapped after validation; the returned path
/// (`dir_path`-prefixed) is only the identifier the helper
/// script and cleanup use afterwards.
#[cfg(unix)]
pub(crate) fn write_token_file(
    token: &str,
    dir_fd: &std::fs::File,
    dir_path: &Path,
) -> Option<PathBuf> {
    use std::io::Write;
    use std::sync::atomic::AtomicU64;
    static TOKEN_COUNTER: AtomicU64 = AtomicU64::new(0);
    let name = format!(
        "caduceus-credtoken-{}-{}",
        std::process::id(),
        TOKEN_COUNTER.fetch_add(1, Ordering::SeqCst)
    );
    let mut file = openat_create_new(dir_fd, &name, 0o600)?;
    file.write_all(token.as_bytes()).ok()?;
    file.write_all(b"\n").ok()?;
    Some(dir_path.join(name))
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
    dir_fd: &std::fs::File,
    dir_path: &Path,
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
    let name = format!(
        "caduceus-credhelper-{}-{}",
        std::process::id(),
        HELPER_COUNTER.fetch_add(1, Ordering::SeqCst)
    );
    let script = format!(
        "#!/bin/sh\n[ \"$1\" = get ] || exit 0\nread -r token < '{token_path}'\nprintf 'username={username}\\npassword=%s\\n' \"$token\"\n"
    );
    // O_CREAT|O_EXCL below the validated descriptor +
    // restrictive mode: a predictable name must never
    // follow a pre-planted symlink entry.
    let mut file = openat_create_new(dir_fd, &name, 0o700)?;
    file.write_all(script.as_bytes()).ok()?;
    drop(file);
    Some(dir_path.join(name))
}
