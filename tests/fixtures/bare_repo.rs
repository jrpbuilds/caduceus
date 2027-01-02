//! Fast bare-repo fixture for review and worker tests.
//!
//! Builds a two-commit bare repository (`base`, then `head` on
//! `main`) with one `git init --bare` plus one `git
//! fast-import` stream, both fsync-free, instead of a working
//! tree, per-commit index writes, and a bare clone. Paths are
//! repo-relative and validated before quoting; the git
//! environment carries no inherited `GIT_*` variables. `head`
//! always descends from `base`, even when it changes nothing.

#![allow(dead_code)]

use caduceus::repo::mirror::BareMirror;
use caduceus::review::RepositoryId;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GitMode {
    File,
    Executable,
    Symlink,
}

impl GitMode {
    fn as_str(self) -> &'static str {
        match self {
            GitMode::File => "100644",
            GitMode::Executable => "100755",
            GitMode::Symlink => "120000",
        }
    }
}

pub struct BareRepoFixture {
    pub path: PathBuf,
    pub base_sha: String,
    pub head_sha: String,
}

impl BareRepoFixture {
    pub fn mirror(&self, owner: &str, repo: &str) -> BareMirror {
        BareMirror::new(
            self.path.clone(),
            String::new(),
            RepositoryId {
                owner: owner.to_string(),
                repo: repo.to_string(),
            },
        )
    }
}

enum HeadOp {
    Put(String, GitMode, Vec<u8>),
    Delete(String),
    Rename { from: String, to: String },
}

#[derive(Default)]
pub struct BareRepoBuilder {
    base_files: Vec<(String, GitMode, Vec<u8>)>,
    head_ops: Vec<HeadOp>,
}

impl BareRepoBuilder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn base_file(&mut self, path: &str, content: impl AsRef<[u8]>) -> &mut Self {
        self.base_file_with_mode(path, GitMode::File, content)
    }

    pub fn base_file_with_mode(
        &mut self,
        path: &str,
        mode: GitMode,
        content: impl AsRef<[u8]>,
    ) -> &mut Self {
        self.base_files
            .push((path.to_string(), mode, content.as_ref().to_vec()));
        self
    }

    pub fn base_symlink(&mut self, path: &str, target: impl AsRef<[u8]>) -> &mut Self {
        self.base_file_with_mode(path, GitMode::Symlink, target)
    }

    pub fn head_file(&mut self, path: &str, content: impl AsRef<[u8]>) -> &mut Self {
        self.head_file_with_mode(path, GitMode::File, content)
    }

    pub fn head_file_with_mode(
        &mut self,
        path: &str,
        mode: GitMode,
        content: impl AsRef<[u8]>,
    ) -> &mut Self {
        self.head_ops.push(HeadOp::Put(
            path.to_string(),
            mode,
            content.as_ref().to_vec(),
        ));
        self
    }

    pub fn head_symlink(&mut self, path: &str, target: impl AsRef<[u8]>) -> &mut Self {
        self.head_file_with_mode(path, GitMode::Symlink, target)
    }

    pub fn head_delete(&mut self, path: &str) -> &mut Self {
        self.head_ops.push(HeadOp::Delete(path.to_string()));
        self
    }

    pub fn head_rename(&mut self, from: &str, to: &str) -> &mut Self {
        self.head_ops.push(HeadOp::Rename {
            from: from.to_string(),
            to: to.to_string(),
        });
        self
    }

    pub fn build(&self, bare_path: &Path) -> BareRepoFixture {
        if let Some(parent) = bare_path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent).expect("create bare repo parent");
            }
        }
        let mut init = Command::new("git");
        init.args([
            "-c",
            "core.fsync=none",
            "-c",
            "gc.auto=0",
            "init",
            "--bare",
            "-q",
            "-b",
            "main",
            "--template=",
        ])
        .arg("--")
        .arg(bare_path);
        scrub_git_env(&mut init);
        let init_output = init.output().expect("git init --bare spawn");
        assert!(
            init_output.status.success(),
            "git init --bare failed ({}): {}",
            init_output.status,
            String::from_utf8_lossy(&init_output.stderr)
        );

        let stream = self.fast_import_stream();
        let mut import = Command::new("git");
        import
            .arg("-C")
            .arg(bare_path)
            .args([
                "-c",
                "core.fsync=none",
                "-c",
                "gc.auto=0",
                "fast-import",
                "--quiet",
                "--done",
                "--date-format=raw",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        scrub_git_env(&mut import);
        let mut child = import.spawn().expect("git fast-import spawn");
        let mut stdin = child.stdin.take().expect("fast-import stdin piped");
        let stream_ref = &stream;
        let (output, write_result) = std::thread::scope(|scope| {
            let writer = scope.spawn(move || {
                let result = stdin.write_all(stream_ref);
                drop(stdin);
                result
            });
            let output = child.wait_with_output().expect("git fast-import wait");
            let write_result = writer.join().expect("fast-import writer thread");
            (output, write_result)
        });
        assert!(
            output.status.success(),
            "git fast-import failed ({}): {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        write_result.expect("write fast-import stream");

        let stdout = String::from_utf8(output.stdout).expect("fast-import stdout utf8");
        let lines: Vec<&str> = stdout.lines().filter(|line| !line.is_empty()).collect();
        assert_eq!(
            lines.len(),
            2,
            "fast-import get-mark must yield base and head shas, got {lines:?}"
        );
        for sha in &lines {
            assert!(
                sha.len() == 40 && sha.bytes().all(|b| b.is_ascii_hexdigit()),
                "fast-import returned a non-sha mark: {sha:?}"
            );
        }
        BareRepoFixture {
            path: bare_path.to_path_buf(),
            base_sha: lines[0].to_string(),
            head_sha: lines[1].to_string(),
        }
    }

    pub fn build_mirror(
        &self,
        bare_path: &Path,
        owner: &str,
        repo: &str,
    ) -> (BareMirror, String, String) {
        let fixture = self.build(bare_path);
        let mirror = fixture.mirror(owner, repo);
        (mirror, fixture.base_sha, fixture.head_sha)
    }

    fn fast_import_stream(&self) -> Vec<u8> {
        let mut stream: Vec<u8> = Vec::new();
        stream.extend_from_slice(b"commit refs/heads/main\nmark :1\n");
        stream.extend_from_slice(b"committer Test <t@t> 1700000000 +0000\n");
        stream.extend_from_slice(b"data 4\nbase\n");
        for (path, mode, content) in &self.base_files {
            push_put(&mut stream, mode, path, content);
        }
        stream.extend_from_slice(b"\ncommit refs/heads/main\nmark :2\n");
        stream.extend_from_slice(b"committer Test <t@t> 1700000001 +0000\n");
        stream.extend_from_slice(b"data 4\nhead\nfrom :1\n");
        for op in &self.head_ops {
            match op {
                HeadOp::Put(path, mode, content) => push_put(&mut stream, mode, path, content),
                HeadOp::Delete(path) => {
                    stream.extend_from_slice(b"D ");
                    stream.extend_from_slice(quote_fast_import_path(path).as_bytes());
                    stream.extend_from_slice(b"\n");
                }
                HeadOp::Rename { from, to } => {
                    stream.extend_from_slice(b"R ");
                    stream.extend_from_slice(quote_fast_import_path(from).as_bytes());
                    stream.extend_from_slice(b" ");
                    stream.extend_from_slice(quote_fast_import_path(to).as_bytes());
                    stream.extend_from_slice(b"\n");
                }
            }
        }
        stream.extend_from_slice(b"\nget-mark :1\nget-mark :2\ndone\n");
        stream
    }
}

fn push_put(stream: &mut Vec<u8>, mode: &GitMode, path: &str, content: &[u8]) {
    stream.extend_from_slice(b"M ");
    stream.extend_from_slice(mode.as_str().as_bytes());
    stream.extend_from_slice(b" inline ");
    stream.extend_from_slice(quote_fast_import_path(path).as_bytes());
    stream.extend_from_slice(b"\ndata ");
    stream.extend_from_slice(content.len().to_string().as_bytes());
    stream.extend_from_slice(b"\n");
    stream.extend_from_slice(content);
    stream.extend_from_slice(b"\n");
}

fn scrub_git_env(cmd: &mut Command) {
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("GIT_") {
            cmd.env_remove(&key);
        }
    }
    cmd.env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0");
}

fn quote_fast_import_path(path: &str) -> String {
    assert!(!path.is_empty(), "fast-import path must not be empty");
    assert!(
        !path.contains('\0'),
        "fast-import path must not contain NUL: {path:?}"
    );
    assert!(
        !path.starts_with('/') && !path.ends_with('/'),
        "fast-import path must be repo-relative without leading/trailing '/': {path:?}"
    );
    for component in path.split('/') {
        assert!(
            !component.is_empty() && component != "." && component != "..",
            "fast-import path has an empty or dot component: {path:?}"
        );
    }
    let mut quoted: Vec<u8> = Vec::with_capacity(path.len() + 2);
    quoted.push(b'"');
    for byte in path.bytes() {
        match byte {
            b'\\' => quoted.extend_from_slice(b"\\\\"),
            b'"' => quoted.extend_from_slice(b"\\\""),
            b'\n' => quoted.extend_from_slice(b"\\n"),
            b'\r' => quoted.extend_from_slice(b"\\r"),
            b'\t' => quoted.extend_from_slice(b"\\t"),
            0x00..=0x1F | 0x7F => quoted.extend_from_slice(format!("\\{byte:03o}").as_bytes()),
            _ => quoted.push(byte),
        }
    }
    quoted.push(b'"');
    String::from_utf8(quoted).expect("quoted fast-import path is utf8")
}
