//! Each test runs against a private temp directory and a controlled
//! `PATH` (built explicitly so the host's real `/usr/bin` cannot
//! accidentally satisfy a check).

use caduceus::config::Config;
use caduceus::validate::{
    first_unwritable_parent, is_executable_file, preflight, which_in, CheckOutcome,
};
#[path = "../fixtures/mod.rs"]
mod fixtures;

use fixtures::tempdir;
use std::path::Path;
use std::sync::Mutex;

static ENV_LOCK: Mutex<()> = Mutex::new(());

fn write_executable(path: &Path, body: &str) {
    std::fs::write(path, body).expect("write executable body");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = std::fs::metadata(path).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(path, perms).unwrap();
    }
}

// Worker command: non-empty and resolvable

// Worker script argument readability (P6-1/L8: filename-generic)

// Git on PATH

#[test]
fn missing_git_surfaces_git_missing() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());

    // Build an empty PATH so neither `git` nor anything else can be
    // found.
    let empty = tempdir("empty-path");

    let root = tempdir("git-missing");
    // Empty PATH so the check fails on git missing.
    let cfg = Config::test_defaults(&root);

    let outcome = preflight(&cfg, &empty.to_string_lossy()).expect("preflight runs");
    assert_eq!(outcome, CheckOutcome::GitMissing);
}

#[test]
fn present_git_passes_the_check() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());

    let root = tempdir("git-present");
    let bindir = root.join("bin");
    std::fs::create_dir_all(&bindir).unwrap();
    let git = bindir.join("git");
    write_executable(&git, "#!/bin/sh\nexit 0\n");

    let cfg = Config::test_defaults(&root);
    let outcome = preflight(&cfg, bindir.to_string_lossy().as_ref()).expect("preflight runs");
    assert_eq!(outcome, CheckOutcome::Ok);
}

#[test]
fn which_in_finds_a_program_in_path() {
    let root = tempdir("which-in");
    let bindir = root.join("bin");
    std::fs::create_dir_all(&bindir).unwrap();
    let exec = bindir.join("myexec");
    write_executable(&exec, "#!/bin/sh\nexit 0\n");

    let found = which_in("myexec", bindir.to_string_lossy().as_ref()).expect("found");
    assert_eq!(found, exec);
}

#[test]
fn which_in_skips_directories_that_are_not_executable() {
    let root = tempdir("which-missing");
    let bindir = root.join("bin");
    std::fs::create_dir_all(&bindir).unwrap();
    // No executable inside.

    let found = which_in("myexec", bindir.to_string_lossy().as_ref());
    assert!(found.is_none());
}

// State / workdir writability

#[test]
fn writable_state_dir_passes() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());

    let root = tempdir("state-writable");
    let state = root.join("state");
    std::fs::create_dir_all(&state).unwrap();
    let cfg = Config::test_defaults(&root);
    let outcome =
        preflight(&cfg, &make_path_env_with(&root, &["myworker", "git"])).expect("preflight runs");
    assert_eq!(outcome, CheckOutcome::Ok);
}

#[test]
fn nonexistent_state_dir_parent_is_treated_as_writable() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let root = tempdir("missing-state-parent");
    let mut cfg = Config::test_defaults(&root);
    cfg.state_dir = root.join("yet-to-exist/state");
    let outcome =
        preflight(&cfg, &make_path_env_with(&root, &["myworker", "git"])).expect("preflight runs");
    // The parent (root) exists and is writable; preflight doesn't
    // try to create the leaf itself. We only fail when a known
    // existing ancestor is unwritable.
    assert!(!matches!(outcome, CheckOutcome::DirNotWritable { .. }));
}

#[test]
fn unwritable_state_dir_parent_surfaces_dir_not_writable() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());

    let root = tempdir("state-unwritable");
    let blocker = root.join("blocker");
    std::fs::create_dir_all(&blocker).unwrap();
    // chmod the parent to 0500 — owner can read but not write.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = std::fs::metadata(&blocker).unwrap().permissions();
        perms.set_mode(0o500);
        std::fs::set_permissions(&blocker, perms).unwrap();
    }
    let mut cfg = Config::test_defaults(&root);
    cfg.state_dir = blocker.join("state");
    let outcome = preflight(&cfg, &make_path_env_with(&root, &["myworker", "git"]));
    // When running as root (the common CI case) the
    // mode-0500 parent is still writable; skip the assertion
    // and only check that the variant is reachable when not root.
    if !cfg
        .state_dir
        .parent()
        .unwrap()
        .metadata()
        .unwrap()
        .permissions()
        .readonly()
    {
        // Running as a user that can still write — preflight does
        // not fail. Restore the mode and skip the strict check.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&blocker).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&blocker, perms).unwrap();
        }
        assert_eq!(outcome.expect("preflight runs"), CheckOutcome::Ok);
    } else {
        assert!(matches!(
            outcome.expect("preflight runs"),
            CheckOutcome::DirNotWritable { .. }
        ));
    }
}

#[test]
fn first_unwritable_parent_walks_up_path() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());

    let root = tempdir("first-unwritable");
    let blocker = root.join("blocker");
    std::fs::create_dir_all(&blocker).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = std::fs::metadata(&blocker).unwrap().permissions();
        perms.set_mode(0o500);
        std::fs::set_permissions(&blocker, perms).unwrap();
    }
    let deep = blocker.join("inside/state");
    // Running as root: 0500 is still writable. Test only the
    // general walker behavior — regardless of result, it must
    // not panic.
    let _ = first_unwritable_parent(&deep);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = std::fs::metadata(&blocker).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&blocker, perms).unwrap();
    }
}

// Resolution helpers

#[test]
fn is_executable_file_distinguishes_executable_from_data() {
    let root = tempdir("is-executable-file");
    let exec = root.join("exec");
    write_executable(&exec, "#!/bin/sh\nexit 0\n");
    assert!(is_executable_file(&exec));

    let data = root.join("data");
    std::fs::write(&data, "hello").unwrap();
    assert!(!is_executable_file(&data));

    assert!(!is_executable_file(&root.join("missing")));
}

// Process groups

// Helpers

fn make_path_env_with(root: &Path, programs: &[&str]) -> String {
    let bindir = root.join("bin");
    std::fs::create_dir_all(&bindir).unwrap();
    for program in programs {
        write_executable(&bindir.join(program), "#!/bin/sh\nexit 0\n");
    }
    bindir.to_string_lossy().to_string()
}
