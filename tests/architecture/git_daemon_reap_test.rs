//! Git daemon startup, cleanup and stale-owner recovery.
//!
//! The reaper tests stage roots under the shared temporary directory. Only an
//! unlocked root with a matching daemon identity may cause a signal. The missing
//! executable probe runs with a private temporary directory and PATH in a child.

#[path = "../fixtures/mod.rs"]
mod fixtures;

use std::fs;
use std::net::TcpStream;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use nix::errno::Errno;
use nix::fcntl::{Flock, FlockArg};
use nix::sys::signal::{kill, killpg, Signal};
use nix::unistd::Pid;
use tempfile::TempDir;

use fixtures::{free_port_127, reap_stale_git_daemons, wait_for_port_127, GitDaemon};

#[test]
fn missing_git_daemon_reports_early_exit_and_bounded_log() {
    const ORIGINAL_PATH: &str = "_CADUCEUS_DAEMON_PROBE_PATH";
    if std::env::var_os(ORIGINAL_PATH).is_some() {
        GitDaemon::start("missing", "owner", "repo");
        return;
    }

    let sandbox = TempDir::new().unwrap();
    let path = std::env::var_os("PATH").unwrap();
    fixtures::write_executable_script(
        sandbox.path(),
        "git",
        r#"#!/bin/sh
[ -n "$_CADUCEUS_DAEMON_PROBE_PATH" ] || exit 0
if [ "$1" = daemon ]; then
    printf 'git: daemon is unavailable%8192sTRUNCATE_ME\n' '' >&2
    exit 127
fi
PATH=$_CADUCEUS_DAEMON_PROBE_PATH exec git "$@"
"#,
    );
    let started = Instant::now();
    let output = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "missing_git_daemon_reports_early_exit_and_bounded_log",
            "--nocapture",
        ])
        .env(ORIGINAL_PATH, path)
        .env("PATH", sandbox.path())
        .env("TMPDIR", sandbox.path())
        .env("RUST_BACKTRACE", "0")
        .output()
        .expect("run missing git daemon probe");
    let elapsed = started.elapsed();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !output.status.success()
            && stderr.contains("git daemon exited before becoming ready")
            && stderr.contains("exit status: 127")
            && stderr.contains("git: daemon is unavailable")
            && !stderr.contains("TRUNCATE_ME"),
        "expected a bounded early-exit diagnostic, got {stderr}"
    );
    assert!(
        elapsed < Duration::from_secs(5),
        "waited for the full readiness timeout: {elapsed:?}"
    );
    assert!(
        fs::read_dir(sandbox.path())
            .unwrap()
            .all(|entry| entry.unwrap().file_name() == "git"),
        "failed startup leaked the daemon root"
    );
}

/// AC1 — the interrupted-run regression: a stale orphan (leaked root +
/// pidfile + unheld owner lock + live `git daemon`) is reaped; the
/// daemon is dead and the root is gone.
#[test]
#[serial_test::serial]
fn reaps_orphaned_daemon_from_dead_run() {
    let sandbox = TempDir::with_prefix("caduceus-origin-reap-").expect("stale root");
    let root = sandbox.path();
    let gitroot = root.join("gitroot");
    fs::create_dir_all(&gitroot).expect("mkdir gitroot");

    // Lock file + owner guard, exactly like `GitDaemon::start`, then
    // simulate the owner's death: dropping the guard releases the
    // flock (kernel semantics) while the file itself remains.
    fs::File::create(root.join("git-daemon.lock")).expect("create lock");
    let lock_file = fs::File::open(root.join("git-daemon.lock")).expect("open lock");
    let guard = Flock::lock(lock_file, FlockArg::LockExclusiveNonblock).expect("owner lock");

    let port = free_port_127();
    let log_path = root.join("git-daemon.log");
    let log = fs::File::create(&log_path).expect("create log");
    // Guard the child so a failure inside this test (readiness panic,
    // broken reaper) cannot leak a real daemon or signal a reaped pid.
    struct KillOnDrop {
        child: Option<Child>,
        reaped: bool,
    }
    impl Drop for KillOnDrop {
        fn drop(&mut self) {
            if self.reaped {
                return;
            }
            let Some(mut c) = self.child.take() else {
                return;
            };
            // try_wait reports (and caches) the status of an exited
            // child; a reaped pid may be recycled, so only a live
            // child is signalled.
            if matches!(c.try_wait(), Ok(Some(_))) {
                return;
            }
            let _ = killpg(Pid::from_raw(c.id() as i32), Signal::SIGKILL);
            let _ = c.kill();
            let _ = c.wait();
        }
    }
    let mut daemon_child = KillOnDrop {
        child: Some(
            Command::new("git")
                .args([
                    "daemon",
                    "--reuseaddr",
                    "--listen=127.0.0.1",
                    &format!("--port={port}"),
                    &format!("--base-path={}", gitroot.display()),
                    "--export-all",
                ])
                .stdin(Stdio::null())
                .stdout(Stdio::from(log.try_clone().expect("clone log")))
                .stderr(Stdio::from(log))
                .process_group(0)
                .spawn()
                .expect("spawn git daemon"),
        ),
        reaped: false,
    };
    wait_for_port_127(
        port,
        daemon_child.child.as_mut().unwrap(),
        &log_path,
        Duration::from_secs(5),
    );

    let pid = daemon_child.child.as_ref().expect("child present").id();
    fs::write(root.join("git-daemon.pid"), format!("{pid}\n")).expect("write pidfile");

    // Owner death: the flock is released when the guard and its file
    // are dropped. The daemon keeps running, reparented like a real
    // orphan.
    drop(guard);

    let pid = Pid::from_raw(pid as i32);
    assert!(
        kill(pid, None).is_ok(),
        "pre-reap sanity: the orphaned daemon must still be alive"
    );

    let summary = reap_stale_git_daemons();

    // Outcome-based (not `daemons_killed == 1`): under the full
    // parallel gate a sibling binary's own start()-reap may legally
    // perform the kill first; the outcome is identical either way.
    // `try_wait` (not kill(pid, 0)) asserts death because the daemon
    // is our own child and must be reaped by this test.
    let deadline = Instant::now() + Duration::from_secs(5);
    let status = loop {
        match daemon_child.child.as_mut().unwrap().try_wait() {
            Ok(Some(s)) => {
                daemon_child.reaped = true;
                break s;
            }
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(50));
            }
            Ok(None) => {
                let _ = killpg(pid, Signal::SIGKILL);
                let mut c = daemon_child.child.take().unwrap();
                let _ = c.kill();
                let _ = c.wait();
                daemon_child.reaped = true;
                panic!("reaped daemon did not die within 5s; summary {summary:?}");
            }
            Err(e) => {
                let _ = killpg(pid, Signal::SIGKILL);
                let mut c = daemon_child.child.take().unwrap();
                let _ = c.kill();
                let _ = c.wait();
                daemon_child.reaped = true;
                panic!("try_wait after reap: {e}");
            }
        }
    };
    assert_eq!(
        status.signal(),
        Some(9),
        "daemon must be SIGKILLed (summary {summary:?})"
    );

    // The wrapper exiting does not prove the process group is gone:
    // forked connection handlers can outlive it. Poll for both the
    // group and any surviving base-path servers.
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let group_gone = killpg(pid, None) == Err(Errno::ESRCH);
        let survivors = processes_serving_base_path(&gitroot);
        if group_gone && survivors.is_empty() {
            break;
        }
        if Instant::now() >= deadline {
            for survivor in &survivors {
                let _ = kill(*survivor, Signal::SIGKILL);
            }
            let _ = killpg(pid, Signal::SIGKILL);
            panic!("reaped daemon's group survived (survivors {survivors:?})");
        }
        std::thread::sleep(Duration::from_millis(25));
    }

    assert!(
        !root.exists(),
        "stale root must be removed by the reap (summary {summary:?})"
    );
}

/// AC2a — a stale root whose pidfile names a DEAD pid: nothing is
/// killed; the ownerless root (and its pidfile) is removed.
#[test]
#[serial_test::serial]
fn stale_pidfile_with_dead_pid_kills_nothing() {
    let root = TempDir::with_prefix("caduceus-origin-reap-dead-")
        .expect("stale root")
        .keep();
    fs::create_dir_all(root.join("gitroot")).expect("mkdir gitroot");

    // Lock file present but NEVER held: the owner died without ever
    // acquiring (or acquired and the kernel released the flock).
    fs::File::create(root.join("git-daemon.lock")).expect("create lock");

    // A pid that is definitely dead: spawn a child, reap it, use its
    // pid.
    let mut sleeper = Command::new("sleep").arg("1").spawn().expect("spawn sleep");
    let dead_pid = sleeper.id();
    let _ = sleeper.wait().expect("wait sleep");

    fs::write(root.join("git-daemon.pid"), format!("{dead_pid}\n")).expect("write pidfile");

    let summary = reap_stale_git_daemons();

    assert_eq!(
        summary.daemons_killed, 0,
        "a dead pid must never be counted as killed"
    );
    assert!(
        !root.join("git-daemon.pid").exists(),
        "stale pidfile must be removed"
    );
    assert!(
        !root.exists(),
        "ownerless root with a dead pid must be removed"
    );
}

/// AC2b — the critical safety negative: a pidfile pointing at a LIVE
/// process that is NOT a git daemon. The reaper must never signal it;
/// it drops the pidfile and leaves the root.
#[test]
#[serial_test::serial]
fn pidfile_with_unrelated_live_pid_never_kills() {
    let root = TempDir::with_prefix("caduceus-origin-reap-unrelated-")
        .expect("stale root")
        .keep();
    fs::create_dir_all(root.join("gitroot")).expect("mkdir gitroot");
    fs::File::create(root.join("git-daemon.lock")).expect("create lock");

    let mut sleeper = Command::new("sleep")
        .arg("300")
        .spawn()
        .expect("spawn sleep");
    let sleep_pid = sleeper.id();
    fs::write(root.join("git-daemon.pid"), format!("{sleep_pid}\n")).expect("write pidfile");

    let summary = reap_stale_git_daemons();

    assert_eq!(
        summary.daemons_killed, 0,
        "an unrelated live process must never be killed"
    );
    assert!(
        kill(Pid::from_raw(sleep_pid as i32), None).is_ok(),
        "the unrelated process must still be alive"
    );
    assert!(
        !root.join("git-daemon.pid").exists(),
        "the stale pidfile must be removed"
    );
    assert!(
        root.exists(),
        "an identity-mismatch root is left for forensics, not deleted"
    );
    assert!(
        sleeper.try_wait().expect("try_wait sleep").is_none(),
        "the sleep child must still be running"
    );

    // The reaper deliberately left the root, so the TEST must remove
    // it or it litters the shared temp dir (a later run's reap would
    // see a no-pidfile root: harmless, but dirty).
    let _ = sleeper.kill();
    let _ = sleeper.wait();
    let _ = fs::remove_dir_all(&root);
}

/// AC2c — a LIVE test's root (lock held) is invisible to every
/// reaper: the daemon survives, its port still accepts, and the root
/// survives.
#[test]
#[serial_test::serial]
fn live_owned_root_is_never_reaped() {
    let mut daemon = GitDaemon::start("reap-live", "owner", "repo");

    let summary = reap_stale_git_daemons();
    assert_eq!(
        summary.daemons_killed, 0,
        "a live owner's daemon must never be killed"
    );

    let root = daemon.root().to_path_buf();
    assert!(root.exists(), "a live root must survive the reap");

    daemon.wait_until_ready();

    drop(daemon);
    assert!(!root.exists(), "normal Drop must still remove the root");
}

/// AC3 — pidfile lifecycle: written on start and removed on Drop
/// (with the root).
#[test]
#[serial_test::serial]
fn pidfile_written_on_start_removed_on_drop() {
    let daemon = GitDaemon::start("reap-lifecycle", "owner", "repo");

    let root = daemon.root().to_path_buf();
    let pidfile = root.join("git-daemon.pid");
    assert!(pidfile.exists(), "pidfile must exist after start");
    let pid: u32 = fs::read_to_string(&pidfile)
        .expect("read pidfile")
        .trim()
        .parse()
        .expect("pidfile parses");
    assert!(
        kill(Pid::from_raw(pid as i32), None).is_ok(),
        "the recorded pid must be a live process"
    );

    drop(daemon);
    assert!(
        !root.exists(),
        "drop must remove the root (pidfile with it)"
    );
}

// PIDs of live processes whose argv carries
// `--base-path=<gitroot>` — i.e. daemons (or forked connection
// handlers) still serving this fixture root.
#[cfg(target_os = "linux")]
fn processes_serving_base_path(gitroot: &Path) -> Vec<Pid> {
    let mut pids = Vec::new();
    let base_path_arg = format!("--base-path={}", gitroot.display());
    let Ok(entries) = fs::read_dir("/proc") else {
        return pids;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(pid_str) = name.to_str() else {
            continue;
        };
        let Ok(pid_num) = pid_str.parse::<i32>() else {
            continue;
        };
        let Ok(cmdline) = fs::read_to_string(entry.path().join("cmdline")) else {
            continue;
        };
        if cmdline.split('\0').any(|arg| arg == base_path_arg) {
            pids.push(Pid::from_raw(pid_num));
        }
    }
    pids
}

#[cfg(target_os = "macos")]
fn processes_serving_base_path(gitroot: &Path) -> Vec<Pid> {
    let mut pids = Vec::new();
    let base_path_arg = format!("--base-path={}", gitroot.display());
    let Ok(out) = Command::new("ps")
        .args(["-ww", "-axo", "pid=,command="])
        .output()
    else {
        return pids;
    };
    if !out.status.success() {
        return pids;
    }
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        let Some(pid_str) = line.split_whitespace().next() else {
            continue;
        };
        let Ok(pid_num) = pid_str.parse::<i32>() else {
            continue;
        };
        if line.contains(&base_path_arg) {
            pids.push(Pid::from_raw(pid_num));
        }
    }
    pids
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn processes_serving_base_path(_gitroot: &Path) -> Vec<Pid> {
    Vec::new()
}

/// Drop must kill the daemon's whole process group: `git daemon`
/// forks per-connection children into its group, and signalling only
/// the leader used to leave those handlers alive after the fixture
/// root was removed.
#[test]
#[serial_test::serial]
fn drop_kills_git_daemon_process_group() {
    let daemon = GitDaemon::start("drop-pgid", "owner", "repo");
    let root = daemon.root().to_path_buf();
    let gitroot = root.join("gitroot");
    let port = daemon.port();
    let pid: i32 = fs::read_to_string(root.join("git-daemon.pid"))
        .expect("read pidfile")
        .trim()
        .parse()
        .expect("pidfile parses");
    let pgid = Pid::from_raw(pid);

    assert!(
        killpg(pgid, None).is_ok(),
        "daemon process group must exist before drop"
    );
    // Held open across the drop: a real `git daemon` forks a
    // per-connection child for this connection, so the group kill
    // must take that handler down too.
    let _conn =
        TcpStream::connect_timeout(&([127, 0, 0, 1], port).into(), Duration::from_millis(200))
            .expect("daemon port must accept before drop");

    drop(daemon);

    // Bounded poll: a reparented connection child can take a moment
    // to be reaped by init, and a zombie still holds the group.
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let group_gone = killpg(pgid, None) == Err(Errno::ESRCH);
        let survivors = processes_serving_base_path(&gitroot);
        if group_gone && survivors.is_empty() {
            break;
        }
        if Instant::now() >= deadline {
            for survivor in &survivors {
                let _ = kill(*survivor, Signal::SIGKILL);
            }
            let _ = killpg(pgid, Signal::SIGKILL);
            panic!("git daemon process group survived drop (pgid {pid}, survivors {survivors:?})");
        }
        std::thread::sleep(Duration::from_millis(25));
    }

    assert!(!root.exists(), "drop must remove the fixture root");
    assert!(
        TcpStream::connect_timeout(&([127, 0, 0, 1], port).into(), Duration::from_millis(100))
            .is_err(),
        "daemon port must refuse connections after drop"
    );
}
