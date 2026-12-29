//! Exercise Unix shutdown in the real CLI. A paced loop cannot exit normally on its own,
//! and an unanswered loopback discovery request keeps one-shot cleanup pending.

use std::collections::BTreeSet;
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::os::unix::process::ExitStatusExt;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use caduceus::meta::{StateMeta, TickOutcome};
use nix::sys::signal::{kill, Signal};
use nix::unistd::Pid;
use tempfile::TempDir;

const LIMIT: Duration = Duration::from_secs(10);

struct Daemon {
    child: Child,
    root: TempDir,
    api: TcpListener,
}

impl Drop for Daemon {
    fn drop(&mut self) {
        // A failed checkpoint must never leave a daemon blocked on the test's socket or FIFO.
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Daemon {
    fn spawn(root: TempDir, loop_mode: bool) -> Self {
        let dir = root.path();
        let api = TcpListener::bind("127.0.0.1:0").unwrap();
        api.set_nonblocking(true).unwrap();
        let config = dir.join("config.yaml");
        let settings = serde_json::json!({
            "state_dir": dir.join("state"),
            "log_path": dir.join("logs/processor.log"),
            "api_base": format!("http://{}", api.local_addr().unwrap()),
            "review": { "engine": "in_process" },
            "watched_repos": [],
            "poll_interval_seconds": 3600,
        });
        fs::write(&config, serde_yaml::to_string(&settings).unwrap()).unwrap();
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_caduceus"));
        cmd.arg("run");
        if loop_mode {
            cmd.arg("--loop");
            let state = dir.join("state");
            fs::create_dir(&state).unwrap();
            let mut meta = StateMeta::empty();
            meta.last_tick_finished = Some(chrono::Utc::now());
            fs::write(
                state.join("state_meta.json"),
                serde_json::to_vec(&meta).unwrap(),
            )
            .unwrap();
        }
        let child = cmd
            .current_dir(dir)
            .env_clear()
            .env("HOME", dir)
            .env("TMPDIR", dir)
            .env("PATH", std::env::join_paths([dir]).unwrap())
            .env("RUST_LOG", "caduceus::daemon::signals=info")
            .env("CADUCEUS_CONFIG", config)
            .env("CADUCEUS_GITHUB_TOKEN", "signal-test")
            .env("TOKIO_WORKER_THREADS", "2")
            .stdin(Stdio::null())
            .stdout(File::create(dir.join("stdout")).unwrap())
            .stderr(File::create(dir.join("stderr")).unwrap())
            .spawn()
            .expect("spawn daemon");
        Self { child, root, api }
    }

    fn stderr(&self) -> String {
        fs::read_to_string(self.root.path().join("stderr")).unwrap()
    }

    fn meta(&self) -> StateMeta {
        serde_json::from_slice(&fs::read(self.root.path().join("state/state_meta.json")).unwrap())
            .unwrap()
    }

    fn alive(&mut self, stage: &str) {
        if let Some(status) = self.child.try_wait().unwrap() {
            panic!("daemon exited before {stage}: {status}; {}", self.stderr());
        }
    }

    fn until<T>(&mut self, stage: &str, mut observe: impl FnMut(&Self) -> Option<T>) -> T {
        let deadline = Instant::now() + LIMIT;
        loop {
            self.alive(stage);
            if let Some(value) = observe(self) {
                return value;
            }
            assert!(
                Instant::now() < deadline,
                "timeout waiting for {stage}: {}",
                self.stderr()
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn send(&mut self, signal: Signal) {
        self.alive("signal delivery");
        kill(Pid::from_raw(self.child.id() as i32), signal).expect("deliver signal");
    }

    fn wait(&mut self) -> ExitStatus {
        let deadline = Instant::now() + LIMIT;
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                return status;
            }
            assert!(
                Instant::now() < deadline,
                "daemon failed to exit: {}",
                self.stderr()
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn assert_cancelled(&self, signal: Signal) {
        let log = self.stderr();
        assert!(
            log.lines()
                .any(|line| line.contains("operator signal received")
                    && line.contains(signal.as_str())),
            "{log}"
        );
        assert!(log.contains("cancelling tick after drain"), "{log}");
    }

    fn assert_clean_exit(&mut self, signal: Signal) {
        assert_eq!(self.wait().code(), Some(0), "{}", self.stderr());
        self.assert_cancelled(signal);
        assert!(fs::read(self.root.path().join("stdout"))
            .unwrap()
            .is_empty());
    }

    fn idle() -> Self {
        let mut daemon = Self::spawn(tempfile::tempdir().unwrap(), true);
        daemon.until("idle cadence", |d| {
            (d.meta().last_outcome == Some(TickOutcome::SkippedCadence)).then_some(())
        });
        daemon
    }

    fn discovery_request(&mut self, prefix: &[u8]) -> TcpStream {
        let mut request = self.until("discovery connection", |d| match d.api.accept() {
            Ok((stream, _)) => Some(stream),
            Err(e) if e.kind() == ErrorKind::WouldBlock => None,
            Err(e) => panic!("accept discovery: {e}"),
        });
        request.set_nonblocking(true).unwrap();
        let mut bytes = Vec::new();
        self.until("discovery headers", |_| {
            let mut buf = [0; 1024];
            match request.read(&mut buf) {
                Ok(0) => panic!("discovery closed early"),
                Ok(n) => bytes.extend_from_slice(&buf[..n]),
                Err(e) if e.kind() == ErrorKind::WouldBlock => return None,
                Err(e) => panic!("read discovery: {e}"),
            }
            assert!(bytes.len() <= 16384);
            bytes.ends_with(b"\r\n\r\n").then_some(())
        });
        assert!(bytes.starts_with(prefix));
        request
    }

    fn interrupt_discovery(&mut self) -> TcpStream {
        let mut first = self.discovery_request(b"GET /user/repos?");
        self.send(Signal::SIGINT);
        self.until("first cancellation", |d| {
            d.stderr()
                .contains("cancelling tick after drain")
                .then_some(())
        });
        self.assert_cancelled(Signal::SIGINT);
        // The log precedes token cancellation. The same task polls the listener and tick,
        // so a subsequent page request proves the tick resumed after the listener returned.
        let api = self.api.local_addr().unwrap();
        let response = format!(
            "HTTP/1.1 200 OK\r\nLink: <http://{api}/user/repos?page=2>; rel=\"next\"\r\n\
             Content-Length: 2\r\nConnection: close\r\n\r\n[]"
        );
        first.write_all(response.as_bytes()).unwrap();
        self.discovery_request(b"GET /user/repos?page=2 ")
    }
}

#[test]
fn idle_sigint_exits_zero() {
    let mut daemon = Daemon::idle();
    daemon.send(Signal::SIGINT);
    daemon.assert_clean_exit(Signal::SIGINT);
}

#[test]
fn idle_sigterm_exits_zero() {
    let mut daemon = Daemon::idle();
    daemon.send(Signal::SIGTERM);
    daemon.assert_clean_exit(Signal::SIGTERM);
}

#[test]
fn second_signal_during_grace_escalates_to_kill() {
    let mut daemon = Daemon::spawn(tempfile::tempdir().unwrap(), false);
    let _pending = daemon.interrupt_discovery();
    daemon.send(Signal::SIGINT);
    assert_eq!(
        daemon.wait().signal(),
        Some(Signal::SIGKILL as i32),
        "{}",
        daemon.stderr()
    );
    assert!(daemon.stderr().contains("escalating to SIGKILL"));
}

#[test]
fn idle_cancellation_does_not_mutate_state() {
    let mut daemon = Daemon::idle();
    let state = daemon.root.path().join("state");
    let entries = || {
        fs::read_dir(&state)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect::<BTreeSet<_>>()
    };
    let before = (entries(), daemon.meta());
    daemon.send(Signal::SIGINT);
    daemon.assert_clean_exit(Signal::SIGINT);
    assert_eq!((entries(), daemon.meta()), before);
    assert!(!before.0.contains(std::ffi::OsStr::new("state.db")));
    assert!(!state.join("state.json").exists());
}

#[test]
fn daemon_surfaces_cancelled_outcome_on_idle_signal() {
    let mut daemon = Daemon::spawn(tempfile::tempdir().unwrap(), false);
    let mut request = daemon.interrupt_discovery();
    // A malformed list finishes the tick with failure. Only the listener's one-shot
    // cancellation path can turn that result into a successful, silent CLI exit.
    request
        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}")
        .unwrap();
    daemon.assert_clean_exit(Signal::SIGINT);
    let meta = daemon.meta();
    assert_eq!(meta.last_outcome, Some(TickOutcome::Failed));
    assert!(meta
        .last_error
        .unwrap()
        .contains("repository discovery page 2"));
}

#[test]
fn signal_kind_labels_are_stable() {
    assert_eq!(caduceus::signals::SignalKind::Interrupt.label(), "SIGINT");
    assert_eq!(caduceus::signals::SignalKind::Terminate.label(), "SIGTERM");
}

#[test]
fn idle_sigterm_exits_zero_under_startup_stress() {
    for _ in 0..50 {
        // Logging secures its directory before opening the writer. Hold that open at a FIFO
        // so SIGTERM arrives after main blocks signals but before the runtime installs handlers.
        let root = tempfile::tempdir().unwrap();
        let logs = root.path().join("logs");
        fs::create_dir(&logs).unwrap();
        let fifo = logs.join("processor.log");
        nix::unistd::mkfifo(
            &fifo,
            nix::sys::stat::Mode::S_IRUSR | nix::sys::stat::Mode::S_IWUSR,
        )
        .unwrap();
        fs::set_permissions(&logs, fs::Permissions::from_mode(0o710)).unwrap();
        let mut daemon = Daemon::spawn(root, true);
        daemon.until("logging startup", |_| {
            (logs.metadata().unwrap().permissions().mode() & 0o777 == 0o700).then_some(())
        });
        daemon.send(Signal::SIGTERM);
        let _reader = OpenOptions::new()
            .read(true)
            .custom_flags(nix::libc::O_NONBLOCK)
            .open(fifo)
            .unwrap();
        daemon.assert_clean_exit(Signal::SIGTERM);
    }
}
