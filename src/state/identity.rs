//! Portable process identity helpers.
//!
//! A claim identity is formatted as `<uuid>:<epoch>:<start_ticks>`:
//!
//! * `uuid` is a persistent UUID v4 stored in
//!   `<state_dir>/daemon-identity`;
//! * `epoch` is the platform boot-time epoch; and
//! * `start_ticks` is the per-process start value supplied by the P1
//!   [`ProcessIdentity`] provider.
//!
//! The UUID file is never rotated. After a reboot, old claims are therefore
//! distinguishable by `(uuid-mismatch OR epoch-mismatch)`, the same shape as a
//! daemon crash-loop. The reaper still decides whether to reap a claim using
//! process liveness and claim age.

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::Path;

use uuid::Uuid;

#[cfg(target_os = "macos")]
use libc::{c_int, c_uint, c_void};

const DAEMON_IDENTITY_FILENAME: &str = "daemon-identity";

/// Return the persistent daemon UUID, creating it on first use.
///
/// The final file is installed with a same-directory hard link from a fully
/// written and synced temporary file. A hard link avoids replacing a UUID
/// another daemon may have installed concurrently, while preserving the
/// atomic-install property of the identity file.
pub(crate) fn load_or_create_daemon_uuid(state_dir: &Path) -> String {
    let path = state_dir.join(DAEMON_IDENTITY_FILENAME);
    match fs::read_to_string(&path) {
        Ok(contents) => return contents,
        Err(err) if err.kind() != std::io::ErrorKind::NotFound => {
            tracing::debug!(
                error = %err,
                path = %path.display(),
                "daemon identity read failed; using an ephemeral fallback"
            );
            return Uuid::new_v4().to_string();
        }
        Err(_) => {}
    }

    let generated = Uuid::new_v4().to_string();
    if let Err(err) = install_daemon_uuid(&path, state_dir, &generated) {
        tracing::debug!(
            error = %err,
            path = %path.display(),
            "daemon identity creation failed; using an ephemeral fallback"
        );
        return generated;
    }

    fs::read_to_string(&path).unwrap_or(generated)
}

fn install_daemon_uuid(path: &Path, state_dir: &Path, uuid: &str) -> std::io::Result<()> {
    fs::create_dir_all(state_dir)?;
    let tmp = state_dir.join(format!(
        ".{DAEMON_IDENTITY_FILENAME}.{}.{}.tmp",
        std::process::id(),
        Uuid::new_v4()
    ));

    let result = (|| {
        let mut file = OpenOptions::new().write(true).create_new(true).open(&tmp)?;
        set_mode_0600(&file)?;
        file.write_all(uuid.as_bytes())?;
        file.sync_all()?;
        drop(file);

        match fs::hard_link(&tmp, path) {
            Ok(()) => {
                let _ = sync_dir(state_dir);
                Ok(())
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
            Err(err) => Err(err),
        }
    })();

    let cleanup = fs::remove_file(&tmp);
    if result.is_ok() {
        cleanup.map(|_| ())
    } else {
        let _ = cleanup;
        result
    }
}

fn set_mode_0600(file: &File) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

fn sync_dir(dir: &Path) -> std::io::Result<()> {
    match File::open(dir) {
        Ok(file) => file.sync_all(),
        Err(err) => Err(err),
    }
}

/// Read the platform boot-time epoch in seconds.
pub(crate) fn boot_epoch() -> u64 {
    platform_boot_epoch().unwrap_or(0)
}

#[cfg(target_os = "linux")]
fn platform_boot_epoch() -> Option<u64> {
    let timespec = match nix::time::clock_gettime(nix::time::ClockId::CLOCK_BOOTTIME) {
        Ok(timespec) => timespec,
        Err(err) => {
            tracing::debug!(error = %err, "clock_gettime(CLOCK_BOOTTIME) failed");
            return None;
        }
    };
    if timespec.tv_sec() < 0 {
        tracing::debug!(
            seconds = timespec.tv_sec(),
            "clock_gettime(CLOCK_BOOTTIME) returned a negative epoch"
        );
        return None;
    }
    u64::try_from(timespec.tv_sec()).ok()
}

#[cfg(all(unix, not(target_os = "macos"), not(target_os = "linux")))]
fn platform_boot_epoch() -> Option<u64> {
    tracing::debug!("boot epoch is unavailable on this Unix platform");
    None
}

#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
fn platform_boot_epoch() -> Option<u64> {
    const CTL_KERN: libc::c_int = 1;
    const KERN_BOOTTIME: libc::c_int = 21;

    extern "C" {
        fn sysctl(
            name: *mut libc::c_int,
            namelen: libc::c_uint,
            oldp: *mut libc::c_void,
            oldlenp: *mut libc::size_t,
            newp: *mut libc::c_void,
            newlen: libc::size_t,
        ) -> libc::c_int;
    }

    let mut name = [CTL_KERN, KERN_BOOTTIME];
    let mut boot_time = libc::timeval {
        tv_sec: 0,
        tv_usec: 0,
    };
    let mut old_len = std::mem::size_of::<libc::timeval>() as libc::size_t;
    let result = unsafe {
        sysctl(
            name.as_mut_ptr(),
            name.len() as libc::c_uint,
            (&mut boot_time as *mut libc::timeval).cast(),
            &mut old_len,
            std::ptr::null_mut(),
            0,
        )
    };
    if result != 0 {
        tracing::debug!(
            error = %std::io::Error::last_os_error(),
            "sysctl(KERN_BOOTTIME) failed"
        );
        return None;
    }
    if old_len != std::mem::size_of::<libc::timeval>() as libc::size_t {
        tracing::debug!(
            old_len,
            expected = std::mem::size_of::<libc::timeval>(),
            "sysctl(KERN_BOOTTIME) returned an unexpected size"
        );
        return None;
    }
    u64::try_from(boot_time.tv_sec).ok()
}

#[cfg(not(unix))]
fn platform_boot_epoch() -> Option<u64> {
    tracing::debug!("boot epoch is unavailable on this platform");
    None
}

/// Return the current process start ticks through P1's platform provider.
/// Unsupported platforms and unobservable processes degrade to zero, which
/// preserves the old helper's best-effort behavior.
pub(crate) fn identity_start_ticks(pid: u32) -> u64 {
    let Ok(pid) = i32::try_from(pid) else {
        tracing::debug!(pid, "process id does not fit the identity provider");
        return 0;
    };
    IDENTITY.start_ticks(pid).unwrap_or(0)
}

/// Compose the opaque process identity stored in a claim file.
pub fn process_start_identity(state_dir: &Path, pid: u32) -> String {
    format!(
        "{}:{}:{}",
        load_or_create_daemon_uuid(state_dir),
        boot_epoch(),
        identity_start_ticks(pid)
    )
}

// Platform process identity (relocated from the deleted worker
// supervisor in P6-4; the reaper and claim formatting are the
// surviving consumers).

/// Process identity operations used to distinguish a live process from a
/// recycled PID.
pub trait ProcessIdentity: Sync {
    fn start_ticks(&self, pid: i32) -> Option<u64>;
    fn is_alive(&self, pid: i32) -> bool;
    fn verify(&self, pid: i32, expected_start_ticks: u64) -> bool;
}

#[cfg(target_os = "macos")]
const PROC_PIDTBSDINFO: c_int = 3;

#[cfg(target_os = "macos")]
#[allow(non_camel_case_types, dead_code)]
#[repr(C)]
pub(crate) struct proc_bsdinfo {
    pub(crate) pbi_flags: c_uint,
    pub(crate) pbi_status: c_uint,
    pub(crate) pbi_xstatus: c_uint,
    pub(crate) pbi_pid: c_uint,
    pub(crate) pbi_ppid: c_uint,
    pub(crate) pbi_uid: c_uint,
    pub(crate) pbi_gid: c_uint,
    pub(crate) pbi_ruid: c_uint,
    pub(crate) pbi_rgid: c_uint,
    pub(crate) pbi_svuid: c_uint,
    pub(crate) pbi_svgid: c_uint,
    pub(crate) rfu_1: c_uint,
    pub(crate) pbi_comm: [c_uint; 4],
    pub(crate) pbi_name: [c_uint; 8],
    pub(crate) pbi_nfiles: c_uint,
    pub(crate) pbi_pgid: c_uint,
    pub(crate) pbi_pjobc: c_uint,
    pub(crate) e_tdev: c_uint,
    pub(crate) e_tpgid: c_uint,
    pub(crate) pbi_nice: c_int,
    pub(crate) pbi_start_tv_sec: u64,
    pub(crate) pbi_start_tv_usec: u64,
}

#[cfg(target_os = "macos")]
const _: () = assert!(std::mem::size_of::<proc_bsdinfo>() == 136);

#[cfg(target_os = "macos")]
#[derive(Debug)]
pub struct MacOsProcessIdentity;

#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
impl MacOsProcessIdentity {
    fn read_proc_bsdinfo(&self, pid: i32) -> Option<proc_bsdinfo> {
        extern "C" {
            fn proc_pidinfo(
                pid: c_int,
                flavor: c_int,
                arg: u64,
                buffer: *mut c_void,
                buffersize: c_int,
            ) -> c_int;
        }

        let expected_size = std::mem::size_of::<proc_bsdinfo>() as c_int;
        let mut info = std::mem::MaybeUninit::<proc_bsdinfo>::uninit();
        let returned = unsafe {
            proc_pidinfo(
                pid,
                PROC_PIDTBSDINFO,
                0,
                info.as_mut_ptr().cast(),
                expected_size,
            )
        };
        if returned != expected_size {
            tracing::debug!(
                pid,
                returned,
                expected = expected_size,
                "proc_pidinfo(PROC_PIDTBSDINFO) returned an unexpected size"
            );
            return None;
        }
        if pid <= 0 {
            return None;
        }

        Some(unsafe { info.assume_init() })
    }
}

#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
impl ProcessIdentity for MacOsProcessIdentity {
    /// `proc_pidinfo` succeeds for zombies, so the reaper treats them as live
    /// because the supervisor has not yet reaped them. PID recycling is
    /// disambiguated by the `start_ticks` check rather than by treating
    /// zombies as dead. The `pbi_status` field is intentionally not inspected;
    /// the supervisor owns the wait and the reaper's zombie stance is to leave
    /// the claim alone until that wait completes.
    fn is_alive(&self, pid: i32) -> bool {
        self.read_proc_bsdinfo(pid).is_some()
    }

    fn start_ticks(&self, pid: i32) -> Option<u64> {
        // Encode the timeval as nanoseconds. The source timestamp is only
        // microsecond-precise, so the lowest three digits are always zero.
        // Same-stamp collisions are not tie-broken by PID in this change.
        self.read_proc_bsdinfo(pid)
            .map(|info| info.pbi_start_tv_sec * 1_000_000_000 + info.pbi_start_tv_usec * 1_000)
    }

    fn verify(&self, pid: i32, expected_start_ticks: u64) -> bool {
        self.is_alive(pid) && self.start_ticks(pid) == Some(expected_start_ticks)
    }
}

#[cfg(target_os = "linux")]
#[derive(Debug)]
pub struct LinuxProcessIdentity;

#[cfg(target_os = "linux")]
impl ProcessIdentity for LinuxProcessIdentity {
    fn start_ticks(&self, pid: i32) -> Option<u64> {
        read_proc_starttime_impl(pid)
    }

    fn is_alive(&self, pid: i32) -> bool {
        pid > 0 && Path::new(&format!("/proc/{pid}")).exists()
    }

    fn verify(&self, pid: i32, expected_start_ticks: u64) -> bool {
        read_proc_starttime_impl(pid) == Some(expected_start_ticks)
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
#[derive(Debug)]
pub struct StubProcessIdentity;

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
impl ProcessIdentity for StubProcessIdentity {
    fn start_ticks(&self, _pid: i32) -> Option<u64> {
        None
    }

    fn is_alive(&self, _pid: i32) -> bool {
        false
    }

    fn verify(&self, _pid: i32, _expected_start_ticks: u64) -> bool {
        false
    }
}

#[cfg(target_os = "linux")]
pub static IDENTITY: &dyn ProcessIdentity = &LinuxProcessIdentity;

#[cfg(target_os = "macos")]
pub static IDENTITY: &dyn ProcessIdentity = &MacOsProcessIdentity;

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub static IDENTITY: &dyn ProcessIdentity = &StubProcessIdentity;

/// Parse field 22 (starttime in clock ticks) from a `/proc/<pid>/stat`
/// string. Returns `None` if the line is malformed.
///
/// Per `proc(5)`, the stat line is `pid (comm) state ppid ... starttime ...`
/// where `starttime` is the 22nd field overall. After the `)`, `state` is the
/// first token (field 3), so `starttime` lands at after-paren index 19.
#[cfg(target_os = "linux")]
pub(crate) fn parse_starttime_from_stat(stat: &str) -> Option<u64> {
    let after_paren = stat.rsplit_once(')')?.1;
    let fields: Vec<&str> = after_paren.split_whitespace().collect();
    let starttime = fields.get(19).copied()?;
    starttime.parse::<u64>().ok()
}

/// Test seam: re-export the synthetic-stat parser so integration
/// tests can assert the field-22 contract without owning a runtime.
/// Identical to the private [`parse_starttime_from_stat`].
#[cfg(target_os = "linux")]
#[doc(hidden)]
pub fn parse_starttime_from_stat_for_tests(stat: &str) -> Option<u64> {
    parse_starttime_from_stat(stat)
}

#[cfg(target_os = "linux")]
fn read_proc_starttime_impl(pid: i32) -> Option<u64> {
    let body = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    parse_starttime_from_stat(&body)
}

/// Read process starttime in clock ticks from `/proc/<pid>/stat`,
/// field 22. Returns `None` if the process no longer exists or the
/// stat file cannot be read.
#[cfg(target_os = "linux")]
pub fn read_proc_starttime(pid: i32) -> Option<u64> {
    IDENTITY.start_ticks(pid)
}

/// Return `true` only when *pid* still refers to the same process
/// incarnation whose starttime was *expected_starttime*. Returns
/// `false` if the process has exited (PID recycled) or the starttime
/// differs (PID reuse).
#[cfg(target_os = "linux")]
pub fn verify_identity(pid: i32, expected_starttime: u64) -> bool {
    IDENTITY.verify(pid, expected_starttime)
}

#[cfg(not(target_os = "linux"))]
pub fn read_proc_starttime(_pid: i32) -> Option<u64> {
    None
}
