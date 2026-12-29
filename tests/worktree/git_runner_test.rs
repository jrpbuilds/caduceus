//! Ambient global-config neutralisation pin:
//! `GIT_CONFIG_NOSYSTEM=1` alone does not stop git
//! reading `~/.gitconfig` (or the XDG global file), so a
//! URL-scoped credential helper planted there shadowed
//! the daemon's `-c credential.helper` broker and
//! private-repo fetches presented the wrong credential.
//! `build_command` now also sets `GIT_CONFIG_GLOBAL=
//! /dev/null` when the daemon environment does not
//! already define it explicitly. This pin proves, offline and through the
//! public runner API, that a hostile ambient global
//! config is invisible to daemon git while a raw git
//! under the same environment still reads it (fixture
//! liveness control). An invocation-marker probe is not
//! possible through the runner (child stdin is null, so
//! `git credential fill` cannot be driven); config
//! visibility is the observable that carries the bug.

use caduceus::config::Config;
use caduceus::worktree::GitRunner;
#[path = "../fixtures/mod.rs"]
mod fixtures;

use fixtures::tempdir;
use std::path::Path;
use std::process::Command;

const HELPER_KEY: &str = "credential.https://github.com.helper";

fn scrub_git_config_env(cmd: &mut Command) {
    cmd.env_remove("GIT_CONFIG_GLOBAL")
        .env_remove("GIT_CONFIG_SYSTEM")
        .env_remove("GIT_CONFIG_NOSYSTEM")
        .env_remove("GIT_CONFIG_COUNT")
        .env_remove("GIT_CONFIG_KEY_0")
        .env_remove("GIT_CONFIG_KEY_1")
        .env_remove("GIT_CONFIG_VALUE_0")
        .env_remove("GIT_CONFIG_VALUE_1");
}

/// Snapshot process env for `names` so a pin can restore
/// exactly what it found (values and absence alike). The
/// pins are `#[serial]` (repo convention for
/// process-global env mutation) and restore on exit, so
/// they are also correct under plain parallel `cargo
/// test`, not only under nextest process isolation.
fn snapshot_env(names: &[&'static str]) -> Vec<(&'static str, Option<std::ffi::OsString>)> {
    names
        .iter()
        .map(|name| (*name, std::env::var_os(name)))
        .collect()
}

fn restore_env(saved: &[(&'static str, Option<std::ffi::OsString>)]) {
    for (name, value) in saved {
        match value {
            Some(value) => std::env::set_var(name, value),
            None => std::env::remove_var(name),
        }
    }
}

const AMBIENT_ENV: &[&str] = &[
    "HOME",
    "XDG_CONFIG_HOME",
    "GIT_CONFIG_GLOBAL",
    "GIT_CONFIG_SYSTEM",
    "GIT_CONFIG_NOSYSTEM",
    "GIT_CONFIG_COUNT",
    "GIT_CONFIG_KEY_0",
    "GIT_CONFIG_KEY_1",
    "GIT_CONFIG_VALUE_0",
    "GIT_CONFIG_VALUE_1",
];

#[tokio::test]
#[serial_test::serial]
async fn ambient_global_config_does_not_reach_daemon_git() {
    let saved_env = snapshot_env(AMBIENT_ENV);
    let root = tempdir("runner-global-config");
    let home = root.join("home");
    let xdg = root.join("xdg");
    std::fs::create_dir_all(&home).expect("mkdir hostile home");
    std::fs::create_dir_all(xdg.join("git")).expect("mkdir hostile xdg");
    let hostile_helper = format!("!{}/hostile-helper.sh", home.display());
    std::fs::write(
        home.join(".gitconfig"),
        format!(
            "[credential \"https://github.com\"]\n\thelper = {hostile_helper}\n\
             [canary]\n\tvalue = hostile-home\n"
        ),
    )
    .expect("write hostile .gitconfig");
    std::fs::write(
        xdg.join("git").join("config"),
        "[canary]\n\tvalue = xdg-hostile\n",
    )
    .expect("write hostile xdg gitconfig");

    // Point this process (nextest isolates each test in
    // its own process) at the hostile homes with no
    // GIT_CONFIG_* overrides, mirroring the daemon box.
    std::env::set_var("HOME", &home);
    std::env::set_var("XDG_CONFIG_HOME", &xdg);
    for name in [
        "GIT_CONFIG_GLOBAL",
        "GIT_CONFIG_SYSTEM",
        "GIT_CONFIG_NOSYSTEM",
        "GIT_CONFIG_COUNT",
        "GIT_CONFIG_KEY_0",
        "GIT_CONFIG_KEY_1",
        "GIT_CONFIG_VALUE_0",
        "GIT_CONFIG_VALUE_1",
    ] {
        std::env::remove_var(name);
    }

    // Positive control: raw git under the same hostile
    // environment DOES read both global files.
    let mut control = Command::new("git");
    control.args(["config", "--get", HELPER_KEY]);
    control.env("HOME", &home).env("XDG_CONFIG_HOME", &xdg);
    scrub_git_config_env(&mut control);
    let control = control.output().expect("spawn control git");
    assert!(
        control.status.success(),
        "control git must read hostile global config: {}",
        String::from_utf8_lossy(&control.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&control.stdout).trim(),
        hostile_helper,
        "control proves the URL-scoped helper is live ambient state"
    );

    let mut cfg = Config::test_defaults(&root);
    cfg.repo_storage_root = root.join("repos");
    cfg.git_timeout_seconds = 30;
    let runner = GitRunner::new(&cfg);

    // The incident key: invisible through the runner.
    let scoped = runner
        .run_args_raw_capped(
            "test-ambient-global-scoped",
            ["config", "--get", HELPER_KEY],
            4096,
        )
        .await
        .expect("runner config --get completes as a raw invocation");
    assert_eq!(
        scoped.status,
        Some(1),
        "hostile URL-scoped helper key must be absent (git config exits 1)"
    );
    assert!(
        !String::from_utf8_lossy(&scoped.stdout).contains(&hostile_helper),
        "hostile helper value leaked into daemon git output"
    );

    // Canary sweep: neither global file contributes any
    // key through the runner (covers HOME and XDG paths).
    let list = runner
        .run_args_raw_capped("test-ambient-global-list", ["config", "--list"], 4096)
        .await
        .expect("runner config --list completes");
    let list = String::from_utf8_lossy(&list.stdout);
    restore_env(&saved_env);
    assert!(
        !list.contains("hostile-home"),
        "~/.gitconfig canary visible to daemon git:\n{list}"
    );
    assert!(
        !list.contains("xdg-hostile"),
        "XDG global canary visible to daemon git:\n{list}"
    );
}

/// The other half of the contract: an explicitly
/// inherited `GIT_CONFIG_GLOBAL` is operator/harness
/// intent and must be honoured (the completion-dedup
/// tick harness injects its fixture gitconfig — ident +
/// url.insteadOf rewrite — exactly this way). Only the
/// implicit default read of `~/.gitconfig` is
/// neutralised.
#[tokio::test]
#[serial_test::serial]
async fn explicit_global_config_env_is_respected() {
    let saved_env = snapshot_env(&["GIT_CONFIG_GLOBAL", "GIT_CONFIG_NOSYSTEM"]);
    let root = tempdir("runner-global-explicit");
    let fixture = root.join("fixture-gitconfig");
    let fixture_helper = "!/bin/sh fixture-helper";
    std::fs::write(
        &fixture,
        format!(
            "[credential \"https://github.com\"]\n\thelper = {fixture_helper}\n             [canary]\n\tvalue = explicit-fixture\n"
        ),
    )
    .expect("write fixture gitconfig");

    std::env::set_var("GIT_CONFIG_GLOBAL", &fixture);
    std::env::remove_var("GIT_CONFIG_NOSYSTEM");

    let mut cfg = Config::test_defaults(&root);
    cfg.repo_storage_root = root.join("repos");
    cfg.git_timeout_seconds = 30;
    let runner = GitRunner::new(&cfg);

    let scoped = runner
        .run_args_raw_capped(
            "test-explicit-global-scoped",
            ["config", "--get", HELPER_KEY],
            4096,
        )
        .await
        .expect("runner config --get completes");
    assert_eq!(
        scoped.status,
        Some(0),
        "explicit fixture global must be read"
    );
    assert_eq!(
        String::from_utf8_lossy(&scoped.stdout).trim(),
        fixture_helper,
        "explicit GIT_CONFIG_GLOBAL value must reach daemon git"
    );

    let list = runner
        .run_args_raw_capped("test-explicit-global-list", ["config", "--list"], 4096)
        .await
        .expect("runner config --list completes");
    restore_env(&saved_env);
    assert!(
        String::from_utf8_lossy(&list.stdout).contains("explicit-fixture"),
        "explicit fixture canary must be visible to daemon git"
    );
}

/// The seeded-token credential broker's token
/// file and helper script live in a daemon-private
/// per-invocation directory (`<state_dir>/cred-tmp/<ulid>/`,
/// 0700) — never the shared temp dir — with the token file
/// at 0600, and both files plus the directory are removed
/// when the invocation ends. A delaying local TCP server
/// keeps `git ls-remote` in flight long enough to observe
/// the files mid-invocation; the invocation then fails
/// (server drops the connection), which is fine — the
/// broker files exist for the whole invocation regardless
/// of outcome.
#[cfg(unix)]
#[tokio::test]
async fn credential_files_live_in_daemon_private_cred_tmp() {
    use std::os::unix::fs::MetadataExt;
    use std::time::Duration;

    let root = tempdir("runner-cred-tmp");
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind delay server");
    let port = listener.local_addr().expect("delay server addr").port();
    std::thread::spawn(move || {
        use std::io::Read;
        if let Ok((mut stream, _)) = listener.accept() {
            let mut buf = [0u8; 1024];
            let _ = stream.read(&mut buf);
            std::thread::sleep(Duration::from_secs(3));
        }
    });

    let mut cfg = Config::test_defaults(&root);
    cfg.github_token = Some("ghp_testtoken_value_xyz".to_string());
    let cred_tmp = cfg.state_dir.join("cred-tmp");
    let runner = GitRunner::new(&cfg);
    let url = format!("http://127.0.0.1:{port}/repo.git");
    let handle = tokio::spawn(async move {
        runner
            .run(
                "cred-tmp-pin",
                &[
                    std::ffi::OsStr::new("ls-remote"),
                    std::ffi::OsStr::new(url.as_str()),
                ],
            )
            .await
    });

    // Poll for the per-invocation subdir while git is in
    // flight against the delaying server.
    let mut observed: Option<(std::path::PathBuf, u32, u32, u32)> = None;
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while observed.is_none() && std::time::Instant::now() < deadline {
        if let Ok(entries) = std::fs::read_dir(&cred_tmp) {
            for entry in entries.flatten() {
                let dir = entry.path();
                if !dir.is_dir() {
                    continue;
                }
                let dir_mode = std::fs::metadata(&dir).expect("cred dir stat").mode() & 0o777;
                let mut token_mode = 0u32;
                let mut helper_mode = 0u32;
                for f in std::fs::read_dir(&dir).expect("cred dir read").flatten() {
                    let name = f.file_name().to_string_lossy().into_owned();
                    let mode = f.metadata().expect("cred file stat").mode() & 0o777;
                    if name.starts_with("caduceus-credtoken-") {
                        token_mode = mode;
                    } else if name.starts_with("caduceus-credhelper-") {
                        helper_mode = mode;
                    }
                }
                observed = Some((dir, dir_mode, token_mode, helper_mode));
                break;
            }
        }
        if observed.is_none() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
    let (dir, dir_mode, token_mode, helper_mode) =
        observed.expect("per-invocation cred dir appears during the seeded invocation");
    assert_eq!(dir_mode, 0o700, "per-invocation cred dir is daemon-private");
    assert_eq!(token_mode, 0o600, "token file is owner-only");
    assert_eq!(helper_mode, 0o700, "helper script is owner-only");
    assert!(
        dir.parent() == Some(cred_tmp.as_path()),
        "cred dir sits under <state_dir>/cred-tmp, not the shared temp dir: {dir:?}"
    );

    // LOW-1 regression: plant an untracked stray file (a
    // partial-write stand-in) in the per-invocation dir.
    // Cleanup must still remove the whole subdir — a bare
    // remove_dir would fail ENOTEMPTY and leak it.
    let stray = dir.join("partial-write-leftover");
    std::fs::write(&stray, b"partial").expect("plant stray file");
    assert!(stray.exists(), "stray file planted in cred dir");

    // The delaying server drops the connection; the
    // invocation ends (error is expected and irrelevant).
    let _ = tokio::time::timeout(Duration::from_secs(15), handle)
        .await
        .expect("invocation task finishes after server drop");

    // Cleanup: parent remains (0700) but the per-invocation
    // dir and both files are gone, stray partial included.
    assert!(
        !dir.exists(),
        "per-invocation cred dir removed despite stray partial file: {dir:?}"
    );
    assert_eq!(
        std::fs::metadata(&cred_tmp).expect("cred-tmp stat").mode() & 0o777,
        0o700,
        "cred-tmp parent is daemon-private"
    );
    let leftovers: Vec<_> = std::fs::read_dir(&cred_tmp)
        .expect("cred-tmp read")
        .flatten()
        .collect();
    assert!(
        leftovers.is_empty(),
        "no credential files or dirs leak after the invocation: {leftovers:?}"
    );
}

// ---------- stale cred-tmp reaping ----------

#[cfg(unix)]
const REAP_TEST_ULID: &str = "01AN4Z07BY79KA1307SR9X4MV3";
#[cfg(unix)]
const REAP_TEST_ULID_ALT: &str = "01AN4Z07BY79KA1307SR9X4MV4";

#[cfg(unix)]
fn seed_cred_tmp_dir(root: &std::path::Path, name: &str) -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt;

    let dir = root.join("cred-tmp").join(name);
    std::fs::create_dir_all(&dir).expect("seed cred dir");
    // Mirror create_cred_tmp_dir: owner-only parent (the reaper
    // refuses a group/other-accessible parent).
    std::fs::set_permissions(
        dir.parent().expect("cred-tmp parent"),
        std::fs::Permissions::from_mode(0o700),
    )
    .expect("seed parent mode");
    std::fs::write(dir.join("caduceus-credtoken-1-0"), "ghp_seed").expect("seed token file");
    dir
}

#[cfg(unix)]
#[test]
fn reap_zero_threshold_reaps_ulid_dir_huge_threshold_keeps_it() {
    use caduceus::worktree::git_runner::reap_stale_cred_tmp_for_tests;
    use std::time::Duration;

    let root = tempdir("reap-thresholds");
    let dir = seed_cred_tmp_dir(&root, REAP_TEST_ULID);
    assert_eq!(
        reap_stale_cred_tmp_for_tests(&root, Duration::from_secs(365 * 86_400)),
        0,
        "fresh dir survives a huge threshold"
    );
    assert!(dir.exists(), "dir kept under huge threshold");
    assert_eq!(
        reap_stale_cred_tmp_for_tests(&root, Duration::ZERO),
        1,
        "zero threshold reaps the stale ULID dir"
    );
    assert!(!dir.exists(), "dir reaped under zero threshold");
}

#[cfg(unix)]
#[test]
fn reap_leaves_foreign_entries_and_missing_parent_alone() {
    use caduceus::worktree::git_runner::reap_stale_cred_tmp_for_tests;
    use std::time::Duration;

    let root = tempdir("reap-foreign");
    let parent = root.join("cred-tmp");
    let foreign_dir = seed_cred_tmp_dir(&root, "keep-me-not-ulid");
    let plain_file = parent.join("plain.txt");
    std::fs::write(&plain_file, "x").expect("seed plain file");
    let target = tempdir("reap-symlink-target");
    let link = parent.join(REAP_TEST_ULID_ALT);
    std::os::unix::fs::symlink(&target, &link).expect("seed symlink");

    assert_eq!(reap_stale_cred_tmp_for_tests(&root, Duration::ZERO), 0);
    assert!(foreign_dir.exists(), "non-ULID dir untouched");
    assert!(plain_file.exists(), "regular file untouched");
    assert!(
        link.symlink_metadata().is_ok(),
        "ULID-named symlink untouched (never followed)"
    );
    assert!(target.exists(), "symlink target untouched");

    let bare = tempdir("reap-missing-parent");
    assert_eq!(
        reap_stale_cred_tmp_for_tests(&bare, Duration::ZERO),
        0,
        "missing cred-tmp parent is a no-op"
    );
}

#[cfg(unix)]
#[test]
fn runner_construction_preserves_fresh_cred_dir() {
    // Production threshold (2× git timeout + 60s) must never
    // reap a just-created dir — the live-invocation protection
    // the age rule exists for. Reaping at construction is
    // pinned positively by the next test.
    let root = tempdir("reap-construction");
    let cfg = Config::test_defaults(&root);
    let dir = seed_cred_tmp_dir(&cfg.state_dir, REAP_TEST_ULID);
    let _runner = GitRunner::new(&cfg);
    assert!(
        dir.exists(),
        "fresh cred dir survives runner construction (production age gate)"
    );
}

#[cfg(unix)]
#[test]
fn runner_construction_reaps_stale_cred_dir() {
    // Positive construction-path pin: a ULID dir older than
    // the production gate is reaped by `GitRunner::new` itself
    // — deleting the construction call must fail this test.
    // The second dir sits 60s inside the gate and must
    // survive, pinning the gate from below too. The gate comes
    // from the production helper seam, so the zero-timeout
    // fallback cannot drift from `with_allowlist`.
    use caduceus::worktree::git_runner::cred_tmp_reap_max_age_for_tests;
    use std::time::{Duration, SystemTime};

    let root = tempdir("reap-construction-stale");
    let cfg = Config::test_defaults(&root);
    let gate = cred_tmp_reap_max_age_for_tests(cfg.git_timeout_seconds);
    let stale = seed_cred_tmp_dir(&cfg.state_dir, REAP_TEST_ULID);
    let borderline = seed_cred_tmp_dir(&cfg.state_dir, REAP_TEST_ULID_ALT);
    let now = SystemTime::now();
    for (dir, age) in [
        (&stale, gate + Duration::from_secs(3600)),
        (&borderline, gate - Duration::from_secs(60)),
    ] {
        let file = std::fs::File::open(dir).expect("open seeded dir");
        file.set_modified(now - age).expect("backdate seeded dir");
    }
    let _runner = GitRunner::new(&cfg);
    assert!(
        !stale.exists(),
        "stale cred dir reaped at runner construction"
    );
    assert!(
        borderline.exists(),
        "cred dir inside production gate survives construction"
    );
}

#[cfg(unix)]
#[test]
fn reap_refuses_untrusted_parent() {
    use caduceus::worktree::git_runner::reap_stale_cred_tmp_for_tests;
    use std::os::unix::fs::PermissionsExt;
    use std::time::Duration;

    // Symlinked parent: a pre-planted cred-tmp link (helper
    // runners root state_dir at the shared /tmp) must not
    // redirect the reaper outside the state dir.
    let root = tempdir("reap-parent-symlink");
    std::fs::create_dir_all(&root).expect("seed root");
    let target = tempdir("reap-parent-target");
    let planted = target.join(REAP_TEST_ULID);
    std::fs::create_dir_all(&planted).expect("seed planted dir");
    std::fs::write(planted.join("caduceus-credtoken-1-0"), "ghp_seed").expect("seed token file");
    std::os::unix::fs::symlink(&target, root.join("cred-tmp")).expect("plant parent symlink");
    assert_eq!(reap_stale_cred_tmp_for_tests(&root, Duration::ZERO), 0);
    assert!(planted.exists(), "symlink target untouched");

    // Group/other-accessible parent: production creates 0700;
    // anything wider is refused rather than walked.
    let root2 = tempdir("reap-parent-mode");
    let dir = seed_cred_tmp_dir(&root2, REAP_TEST_ULID);
    std::fs::set_permissions(
        root2.join("cred-tmp"),
        std::fs::Permissions::from_mode(0o755),
    )
    .expect("widen parent");
    assert_eq!(reap_stale_cred_tmp_for_tests(&root2, Duration::ZERO), 0);
    assert!(dir.exists(), "dir under wide parent untouched");
}

#[cfg(unix)]
#[test]
fn create_refuses_untrusted_parent() {
    use caduceus::worktree::git_runner::create_cred_tmp_dir_for_tests;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    // Symlinked parent: a pre-planted cred-tmp link (helper
    // runners root state_dir at the shared /tmp) must not
    // redirect credential files outside the state dir —
    // create applies the same parent trust rule as reaping.
    let root = tempdir("create-parent-symlink");
    std::fs::create_dir_all(&root).expect("seed root");
    let target = tempdir("create-parent-target");
    std::os::unix::fs::symlink(&target, root.join("cred-tmp")).expect("plant parent symlink");
    assert!(
        create_cred_tmp_dir_for_tests(&root).is_none(),
        "symlinked cred-tmp parent refused at create"
    );
    let leftovers: Vec<_> = std::fs::read_dir(&target)
        .expect("target read")
        .flatten()
        .collect();
    assert!(
        leftovers.is_empty(),
        "nothing created under symlinked parent: {leftovers:?}"
    );

    // Group/other-accessible parent: production creates 0700;
    // a pre-planted wide parent is refused at create too.
    let root2 = tempdir("create-parent-mode");
    let parent2 = root2.join("cred-tmp");
    std::fs::create_dir_all(&parent2).expect("seed wide parent");
    std::fs::set_permissions(&parent2, std::fs::Permissions::from_mode(0o777))
        .expect("widen parent");
    assert!(
        create_cred_tmp_dir_for_tests(&root2).is_none(),
        "0777 cred-tmp parent refused at create"
    );

    // Happy path beside the refusals: a fresh parent is
    // created 0700 with a fresh 0700 per-invocation dir.
    let root3 = tempdir("create-parent-fresh");
    let dir = create_cred_tmp_dir_for_tests(&root3).expect("fresh cred dir created");
    assert!(dir.is_dir(), "fresh cred dir exists: {dir:?}");
    assert_eq!(
        std::fs::metadata(dir.parent().expect("cred parent"))
            .expect("cred parent stat")
            .mode()
            & 0o777,
        0o700,
        "fresh cred-tmp parent is daemon-private"
    );
    assert_eq!(
        std::fs::metadata(&dir).expect("cred dir stat").mode() & 0o777,
        0o700,
        "fresh per-invocation cred dir is daemon-private"
    );
}

/// Pin: `cancel()` on the shared process-wide runner must
/// survive starting another command. Production builds one
/// runner per process; resetting the flag at command start
/// let any new command silently clear a shutdown
/// cancellation, so in-flight git work (holding a clone of
/// the same `Arc<AtomicBool>`) stopped observing it. The
/// await loop checks the flag before its first `try_wait`,
/// so a pre-cancelled run resolves cancelled deterministically
/// even for an instant command.
#[tokio::test]
async fn cancel_survives_starting_another_command() {
    let root = tempdir("runner-cancel-survives");
    let cfg = Config::test_defaults(&root);
    let runner = GitRunner::new(&cfg);
    assert!(!runner.is_cancelled());
    runner.cancel();
    assert!(runner.is_cancelled());
    let out = runner
        .run_in(&cfg, "version", &[std::ffi::OsStr::new("--version")], None)
        .await
        .expect("cancelled run returns an outcome, not an error");
    assert!(out.cancelled, "run started after cancel() must observe it");
    assert!(
        runner.is_cancelled(),
        "starting a command must not clear cancellation"
    );
    let raw = runner
        .run_args_raw("version", ["--version"])
        .await
        .expect("cancelled raw run returns an outcome, not an error");
    assert!(
        raw.cancelled,
        "raw run started after cancel() must observe it"
    );
}

#[cfg(unix)]
#[test]
fn create_refuses_regular_file_parent() {
    use caduceus::worktree::git_runner::create_cred_tmp_dir_for_tests;

    // A regular file squatting on the cred-tmp path is not a
    // usable parent (fd open requires a directory).
    let root = tempdir("create-parent-file");
    std::fs::create_dir_all(&root).expect("seed root");
    std::fs::write(root.join("cred-tmp"), b"not a dir").expect("plant regular file parent");
    assert!(
        create_cred_tmp_dir_for_tests(&root).is_none(),
        "regular-file cred-tmp parent refused at create"
    );
}

#[cfg(unix)]
#[test]
fn cred_tmp_parent_metadata_rule_pins() {
    use caduceus::worktree::git_runner::cred_tmp_parent_metadata_ok_for_tests;

    // Owner-only directory owned by the daemon euid: trusted.
    assert!(cred_tmp_parent_metadata_ok_for_tests(
        true, 1000, 1000, 0o700
    ));
    // Foreign-owned 0700 parent: refused — mode alone does not
    // prove the daemon owns the directory it is about to
    // create credential files in.
    assert!(
        !cred_tmp_parent_metadata_ok_for_tests(true, 1001, 1000, 0o700),
        "foreign-owned parent refused regardless of mode"
    );
    // Group/other-accessible parent: refused.
    assert!(!cred_tmp_parent_metadata_ok_for_tests(
        true, 1000, 1000, 0o755
    ));
    // Non-directory: refused.
    assert!(!cred_tmp_parent_metadata_ok_for_tests(
        false, 1000, 1000, 0o700
    ));
}

#[cfg(unix)]
#[test]
fn cred_files_anchor_to_validated_dir_after_parent_swap() {
    use caduceus::worktree::git_runner::{
        create_cred_tmp_dir_fd_for_tests, write_token_file_fd_for_tests,
    };

    // After the cred dir is created and its fd anchored,
    // swapping the cred-tmp path for a symlink must not
    // redirect credential files: writes go through the fd to
    // the real directory inode.
    let root = tempdir("cred-anchor-swap");
    std::fs::create_dir_all(&root).expect("seed root");
    let (dir, fd) = create_cred_tmp_dir_fd_for_tests(&root).expect("cred dir created");
    let ulid_name = dir.file_name().expect("ulid name").to_owned();

    let parent = root.join("cred-tmp");
    let moved = root.join("cred-tmp-moved");
    std::fs::rename(&parent, &moved).expect("move real parent aside");
    let evil = tempdir("cred-anchor-evil");
    std::os::unix::fs::symlink(&evil, &parent).expect("plant swapped symlink parent");

    let token_path =
        write_token_file_fd_for_tests("tok-secret", &fd, &dir).expect("anchored token write");
    let token_name = token_path.file_name().expect("token file name").to_owned();
    assert!(
        moved.join(&ulid_name).join(&token_name).is_file(),
        "token file landed in the real directory"
    );
    assert!(
        !evil.join(&ulid_name).exists(),
        "nothing created under the swapped symlink target"
    );
}

#[cfg(unix)]
#[test]
fn unlinkat_dir_checked_removes_empty_and_refuses_nonempty() {
    use caduceus::worktree::git_runner::unlinkat_dir_checked_for_tests;
    use std::os::unix::fs::PermissionsExt;

    let root = tempdir("unlinkat-dir");
    let parent = root.join("cred-tmp");
    std::fs::create_dir_all(&parent).expect("seed parent");
    std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o700)).expect("parent mode");

    let empty = parent.join("empty");
    std::fs::create_dir(&empty).expect("seed empty dir");
    unlinkat_dir_checked_for_tests(&parent, "empty").expect("empty dir removed");
    assert!(!empty.exists(), "empty dir gone after unlinkat");

    let full = parent.join("full");
    std::fs::create_dir(&full).expect("seed non-empty dir");
    std::fs::write(full.join("leftover"), b"x").expect("plant leftover");
    assert!(
        unlinkat_dir_checked_for_tests(&parent, "full").is_err(),
        "non-empty dir must not be removed"
    );
    assert!(full.exists(), "non-empty dir remains after failed unlinkat");
}

#[cfg(unix)]
#[test]
fn create_cred_tmp_dir_open_failure_unlinks_mkdir_orphan() {
    use caduceus::worktree::git_runner::create_cred_tmp_dir_open_fail_for_tests;

    let root = tempdir("create-open-fail");
    assert!(
        create_cred_tmp_dir_open_fail_for_tests(&root).is_none(),
        "forced post-mkdir open failure returns None"
    );
    let parent = root.join("cred-tmp");
    let leftovers: Vec<_> = std::fs::read_dir(&parent)
        .expect("cred-tmp parent exists after create attempt")
        .flatten()
        .collect();
    assert!(
        leftovers.is_empty(),
        "no orphaned cred-tmp/<ulid>/ after open failure: {leftovers:?}"
    );
}

const STRIPPED_GIT_ENV: &[&str] = &[
    "CADUCEUS_LLM_API_KEY",
    "CADUCEUS_WORKER_LLM_API_KEY",
    "GIT_CONFIG_COUNT",
    "GIT_CONFIG_KEY_0",
    "GIT_CONFIG_VALUE_0",
    "GIT_SSH_COMMAND",
    "GIT_PROXY_COMMAND",
    "GITHUB_TOKEN",
    "GIT_DIR",
    "GIT_WORK_TREE",
];

// Linked worktrees make Git export GIT_DIR to shell aliases. Use a standalone repo
// even when TMPDIR is inside a checkout. Runner cwd would itself set both Git overrides.
fn env_probe_repo() -> tempfile::TempDir {
    let mut builder = tempfile::Builder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(std::fs::Permissions::from_mode(0o700));
    }
    let repo = builder.tempdir().expect("create env probe directory");
    let init = Command::new("git")
        .env_clear()
        .env("PATH", std::env::var_os("PATH").expect("PATH for git"))
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .args(["init", "--quiet", "--template="])
        .arg(repo.path())
        .output()
        .expect("spawn git init");
    assert!(init.status.success(), "initialize env probe repository");
    repo
}

async fn check_git_child_env(runner: &GitRunner, repo: &Path, names: &[&str]) -> Vec<String> {
    let mut failures = Vec::new();
    for name in names {
        // Shell parameter expansion detects even empty values without printing them.
        let alias = format!(
            r#"alias.caduceus-env=!case "${{{name}+x}}" in x) echo present;; "") echo absent;; esac"#
        );
        let result = runner
            .run_args_raw(
                "env-probe",
                [
                    "-C".as_ref(),
                    repo.as_os_str(),
                    "-c".as_ref(),
                    alias.as_ref(),
                    "caduceus-env".as_ref(),
                ],
            )
            .await;
        match result {
            Ok(out) if out.status == Some(0) && out.stdout == b"absent\n" => {}
            Ok(out) if out.status == Some(0) && out.stdout == b"present\n" => {
                failures.push(format!("{name} leaked"));
            }
            Ok(out) => failures.push(format!("{name} probe failed (status {:?})", out.status)),
            Err(_) => failures.push(format!("{name} probe could not run")),
        }
    }
    failures
}

/// Ambient daemon secrets and git override variables must not
/// reach git children: `build_command` clears the environment
/// and re-applies only the documented allowlist.
#[tokio::test]
#[serial_test::serial]
async fn git_children_do_not_inherit_non_allowlisted_env() {
    let repo = env_probe_repo();
    let mut cfg = Config::test_defaults(repo.path());
    cfg.git_timeout_seconds = 30;
    let saved = snapshot_env(STRIPPED_GIT_ENV);
    std::env::set_var("CADUCEUS_LLM_API_KEY", "llm-secret-canary");
    std::env::set_var("CADUCEUS_WORKER_LLM_API_KEY", "worker-secret-canary");
    std::env::set_var("GIT_CONFIG_COUNT", "1");
    std::env::set_var("GIT_CONFIG_KEY_0", "caduceus.canary");
    std::env::set_var("GIT_CONFIG_VALUE_0", "leaked-config");
    std::env::set_var("GIT_SSH_COMMAND", "ssh -i /tmp/stolen-key");
    std::env::set_var("GIT_PROXY_COMMAND", "proxy-canary");
    std::env::set_var("GITHUB_TOKEN", "ghp_canary_token");
    std::env::set_var("GIT_DIR", "/tmp/hostile-git-dir");
    std::env::set_var("GIT_WORK_TREE", "/tmp/hostile-work-tree");

    let runner = GitRunner::new(&cfg);
    let failures = check_git_child_env(&runner, repo.path(), STRIPPED_GIT_ENV).await;
    // Require a known result so an unsuccessful lookup cannot pass as an absent canary.
    let listed = runner
        .run_args_raw(
            "config-canary",
            [
                "-C".as_ref(),
                repo.path().as_os_str(),
                "-c".as_ref(),
                "caduceus.canary=control".as_ref(),
                "config".as_ref(),
                "--get-all".as_ref(),
                "caduceus.canary".as_ref(),
            ],
        )
        .await;
    restore_env(&saved);
    assert!(failures.is_empty(), "{failures:?}");
    let listed = listed.expect("git config --get-all completes");
    assert!(
        listed.status == Some(0) && listed.stdout == b"control\n",
        "expected only the control value for caduceus.canary (status {:?})",
        listed.status
    );
}

/// `extras` cannot re-introduce a `DENIED_INHERITED_VARS` name
/// after `env_clear`.
#[tokio::test]
#[serial_test::serial]
async fn extras_cannot_reintroduce_denied_inherited_vars() {
    let repo = env_probe_repo();
    let mut cfg = Config::test_defaults(repo.path());
    cfg.git_timeout_seconds = 30;
    let saved = snapshot_env(&["GITHUB_TOKEN"]);
    std::env::set_var("GITHUB_TOKEN", "ghp_extras_canary");

    let runner = GitRunner::with_allowlist(&cfg, vec!["GITHUB_TOKEN".to_string()]);
    let failures = check_git_child_env(&runner, repo.path(), &["GITHUB_TOKEN"]).await;
    restore_env(&saved);
    assert!(failures.is_empty(), "{failures:?}");
}
