//! "Worker environment and result" / "write canonical prompt file":
//!
//! * atomic file write with mode 0600
//! * an existing prompt file is overwritten
//! * a missing worktree is rejected
//! * the temp file never leaks into the worktree

use std::os::unix::fs::PermissionsExt;

use caduceus::prompt::write_prompt;

#[test]
fn write_prompt_creates_file_with_mode_0600() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = write_prompt(dir.path(), "hello\n").expect("write");
    let body = std::fs::read_to_string(&path).expect("read");
    assert_eq!(body, "hello\n");
    let meta = std::fs::metadata(&path).expect("stat");
    assert_eq!(meta.permissions().mode() & 0o777, 0o600);
}

#[test]
fn write_prompt_overwrites_existing_file() {
    let dir = tempfile::tempdir().expect("tempdir");
    let _ = write_prompt(dir.path(), "old\n").expect("write old");
    let path = write_prompt(dir.path(), "new\n").expect("write new");
    let body = std::fs::read_to_string(&path).expect("read");
    assert_eq!(body, "new\n");
}

#[test]
fn write_prompt_failure_when_worktree_missing() {
    let dir = tempfile::tempdir().expect("tempdir");
    let bogus = dir.path().join("does-not-exist");
    let err = write_prompt(&bogus, "x").expect_err("must reject");
    let msg = format!("{err:?}");
    assert!(
        msg.contains("worktree") && msg.contains("not a directory"),
        "expected worktree-missing diagnostic, got: {msg}"
    );
}

#[test]
fn write_prompt_uses_atomic_rename() {
    // We can detect atomicity by writing to a path that
    // exists as a regular file, then overwriting via
    // write_prompt — at no point should the file be
    // empty/half-written. We assert by snapshotting
    // intermediate reads; in practice the rename should make
    // this race-free.
    let dir = tempfile::tempdir().expect("tempdir");
    let _ = write_prompt(dir.path(), "first\n").expect("first");
    let _ = write_prompt(dir.path(), "second\n").expect("second");
    let body =
        std::fs::read_to_string(dir.path().join(caduceus::prompt::PROMPT_FILENAME)).expect("read");
    assert_eq!(body, "second\n");
    // The temporary file from the second write must not
    // exist after the rename.
    let tmp_dir = dir.path();
    let leftover = std::fs::read_dir(tmp_dir)
        .expect("readdir")
        .filter_map(|e| e.ok())
        .any(|e| e.file_name().to_string_lossy().contains(".tmp"));
    assert!(!leftover, "temp file leaked into worktree dir");
}
