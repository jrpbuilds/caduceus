//! #712 binary-worker sandbox pins: the read-only mirror
//! mount shape, conditional env emission, empty command
//! (image entrypoint), mirror-root allow-list, and the
//! stanza signal — plus the harness shape unchanged when
//! binary mode is off (BH-B2/BH-B7/BH-B9/BH-B10/BH-B15 at
//! resolve level; live-image pins ride slice 4).

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

use caduceus::executor::oci_tail::{
    binary_worker_mode, resolved_engine_kind, PREP_INPUT_FILE_NAME,
};
use caduceus::executor::sandbox_renderer::render;
use caduceus::executor::sandbox_spec::{
    resolve_with_env, EngineMode, GitShadowKind, MountLabel, RuntimeFacts, SandboxEngine,
    BINARY_WORKER_ENV_KEYS, WORKER_LLM_API_KEY_ENV,
};
use caduceus::executor::{ExecutorKind, ExecutorSpec, WorkTarget};
use caduceus::infra::config::Config;
use caduceus::infra::error::CaduceusError;
use caduceus::repo::review_worktree::review_worktrees_root;
use caduceus::review::{RepositoryId, ReviewTarget};

const RUN_ID: &str = "run-binary-1";
const WORKER_KEY_VALUE: &str = "sk-worker-test-key";
const HOST_KEY_VALUE: &str = "sk-host-sentinel-value";
const GH_VALUE: &str = "ghp_SENTINEL_GH";

fn cfg_binary_stanza() -> Config {
    let tmp = tempfile::tempdir().expect("tempdir");
    let mut cfg = Config::test_defaults(tmp.path());
    cfg.executor_mode = ExecutorKind::Oci;
    let sandbox = cfg.sandbox.as_mut().expect("sandbox section");
    sandbox.model = Some("test-model".to_string());
    sandbox.pass_env = vec![WORKER_LLM_API_KEY_ENV.to_string()];
    cfg
}

fn pr_target() -> ReviewTarget {
    ReviewTarget {
        repository: RepositoryId {
            owner: "owner".to_string(),
            repo: "repo".to_string(),
        },
        pull_request: 9,
        head_sha: "deadbeefdeadbeefdeadbeefdeadbeefdeadbeef".to_string(),
        base_sha: "cafebabecafebabecafebabecafebabecafebabe".to_string(),
        base_ref: "main".to_string(),
        merge_base: "abcdef01abcdef01abcdef01abcdef01abcdef01".to_string(),
    }
}

fn mirror_root(cfg: &Config) -> PathBuf {
    cfg.repo_storage_root.join("mirrors")
}

fn mirror_path(cfg: &Config) -> PathBuf {
    mirror_root(cfg).join("owner").join("repo.git")
}

fn facts(cfg: &Config, worktree: PathBuf, binary: bool) -> RuntimeFacts {
    RuntimeFacts {
        run_id: RUN_ID.to_string(),
        target: "owner/repo#pr/9".to_string(),
        worker_command: vec!["python3".to_string(), "bridge.py".to_string()],
        worktree,
        output_dir: cfg.state_dir.join("oci-runs").join(RUN_ID).join("output"),
        daemon_id: "test-daemon".to_string(),
        workdir_base: cfg.workdir_base.clone(),
        state_dir: cfg.state_dir.clone(),
        worktree_uid: 4242,
        worktree_gid: 4242,
        engine_mode: EngineMode::Rootful,
        git_shadow_kind: GitShadowKind::File,
        git_shadow_host: cfg
            .state_dir
            .join("oci-runs")
            .join(RUN_ID)
            .join("git-shadow"),
        review_worktree_root: Some(review_worktrees_root(&cfg.repo_storage_root)),
        binary_worker: binary,
        mirror_root: if binary { Some(mirror_root(cfg)) } else { None },
        quarantine_root: None,
    }
}

fn pr_spec(worktree: &Path) -> ExecutorSpec {
    ExecutorSpec {
        self_exe: PathBuf::from("/proc/self/exe"),
        target: WorkTarget::PullRequest(pr_target()),
        worktree: worktree.to_path_buf(),
        run_id: RUN_ID.to_string(),
        context_json: "{}".to_string(),
        worker_command: vec!["python3".to_string(), "bridge.py".to_string()],
        cancellation: tokio_util::sync::CancellationToken::new(),
    }
}

fn parent_env() -> BTreeMap<OsString, OsString> {
    BTreeMap::from([
        (
            OsString::from(WORKER_LLM_API_KEY_ENV),
            OsString::from(WORKER_KEY_VALUE),
        ),
        (
            OsString::from("CADUCEUS_LLM_API_KEY"),
            OsString::from(HOST_KEY_VALUE),
        ),
        (OsString::from("GITHUB_TOKEN"), OsString::from(GH_VALUE)),
    ])
}

fn env_value<'a>(
    spec: &'a caduceus::executor::sandbox_spec::SandboxSpec,
    key: &str,
) -> Option<&'a str> {
    spec.environment()
        .iter()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.as_str())
}

#[test]
fn binary_resolve_mounts_ro_mirror_output_only_and_empty_command() {
    let cfg = cfg_binary_stanza();
    let mirror = mirror_path(&cfg);
    let facts = facts(&cfg, mirror.clone(), true);
    let spec = resolve_with_env(cfg.sandbox(), &facts, &pr_spec(&mirror), &parent_env())
        .expect("binary resolve");

    let workspace = spec.workspace_mount();
    assert_eq!(workspace.host_path, mirror);
    assert_eq!(workspace.container_path, Path::new("/mirror"));
    assert!(workspace.read_only, "mirror mount is read-only");
    assert!(
        spec.git_shadow().is_none(),
        "no .git shadow in binary shape"
    );
    let output = spec.output_mount();
    assert_eq!(output.container_path, Path::new("/output"));
    assert!(!output.read_only, "output stays the sole RW surface");
    assert!(
        spec.command().is_empty(),
        "empty command: the image entrypoint runs (`worker-run`)"
    );

    // Renderer argv: exactly two `-v` mounts, mirror :ro, no
    // `--entrypoint` override, image token still present.
    let argv = render(&spec, SandboxEngine::Docker);
    let mounts: Vec<&String> = argv
        .windows(2)
        .filter(|w| w[0] == "-v")
        .map(|w| &w[1])
        .collect();
    assert_eq!(mounts.len(), 2, "mirror + output only: {mounts:?}");
    assert!(
        mounts.iter().any(|m| m.ends_with(":/mirror:ro,z")),
        "mirror mount renders ro with the shared SELinux label: {mounts:?}"
    );
    assert!(
        mounts.iter().any(|m| m.ends_with(":/output:rw,Z")),
        "output mount renders rw: {mounts:?}"
    );
    assert!(
        !argv.iter().any(|t| t == "--entrypoint"),
        "no entrypoint override in binary mode"
    );
    assert!(argv.iter().any(|t| t == spec.image_ref()), "image present");
}

/// SELinux label pin (binary-worker shape): the shared bare
/// mirror must NOT get the private relabel (`:Z`). The mirror is
/// daemon-owned and concurrent — overlapping containers and host
/// git all use it — so a per-container private MCS label would
/// deny peers and force a recursive relabel of the whole bare
/// repo on every run. It renders the shared label (`:z`); the
/// per-run output bind keeps the private relabel.
#[test]
fn binary_mirror_bind_renders_shared_selinux_label_not_private() {
    for engine in [SandboxEngine::Docker, SandboxEngine::Podman] {
        let cfg = cfg_binary_stanza();
        let mirror = mirror_path(&cfg);
        let facts = facts(&cfg, mirror.clone(), true);
        let spec = resolve_with_env(cfg.sandbox(), &facts, &pr_spec(&mirror), &parent_env())
            .expect("binary resolve");
        assert_eq!(
            spec.workspace_mount().selinux_label,
            MountLabel::Shared,
            "bare mirror is the shared bind on {engine:?}"
        );
        assert_eq!(
            spec.output_mount().selinux_label,
            MountLabel::Private,
            "per-run output bind keeps the private label on {engine:?}"
        );
        let argv = render(&spec, engine);
        let mounts: Vec<&String> = argv
            .windows(2)
            .filter(|w| w[0] == "-v")
            .map(|w| &w[1])
            .collect();
        let expected_mirror = format!("{}:/mirror:ro,z", mirror.display());
        assert!(
            mounts.contains(&&expected_mirror),
            "mirror bind renders the shared SELinux label on {engine:?}: {mounts:?}"
        );
        assert!(
            !mounts.iter().any(|m| m.ends_with(":/mirror:ro,Z")),
            "mirror bind must never carry the private relabel on {engine:?}: {mounts:?}"
        );
        assert!(
            mounts.iter().any(|m| m.ends_with(":/output:rw,Z")),
            "per-run output bind keeps the private relabel on {engine:?}: {mounts:?}"
        );
    }
}

#[test]
fn binary_resolve_admits_fork_quarantine_mirror_path() {
    // Gen-1 finding: fork PRs mount the quarantine clone
    // (`<state_dir>/fork-quarantine/...`), outside the mirror
    // layout; the allow-list admits it only via
    // `quarantine_root`.
    let cfg = cfg_binary_stanza();
    let quarantine_root = caduceus::repo::fork_quarantine::fork_quarantine_root(&cfg.state_dir);
    let mirror = quarantine_root
        .join("owner")
        .join("repo")
        .join("9@deadbeef");
    let mut admitted = facts(&cfg, mirror.clone(), true);
    admitted.mirror_root = None;
    admitted.quarantine_root = Some(quarantine_root);
    let spec = resolve_with_env(cfg.sandbox(), &admitted, &pr_spec(&mirror), &parent_env())
        .expect("quarantine mirror admitted");
    assert_eq!(spec.workspace_mount().host_path, mirror);
    assert!(spec.workspace_mount().read_only);

    // Without the quarantine root admitted, the same path
    // rejects (the pre-fix behaviour for every fork PR).
    let mut unadmitted = facts(&cfg, mirror.clone(), true);
    unadmitted.mirror_root = None;
    assert!(
        resolve_with_env(cfg.sandbox(), &unadmitted, &pr_spec(&mirror), &parent_env()).is_err(),
        "unadmitted quarantine path rejects"
    );
}

#[test]
fn binary_env_emits_input_repo_paths_and_worker_key_only() {
    let cfg = cfg_binary_stanza();
    let mirror = mirror_path(&cfg);
    let facts = facts(&cfg, mirror.clone(), true);
    let spec = resolve_with_env(cfg.sandbox(), &facts, &pr_spec(&mirror), &parent_env())
        .expect("binary resolve");

    assert_eq!(
        env_value(&spec, "CADUCEUS_INPUT_PATH"),
        Some("/output/prep-input.json")
    );
    assert_eq!(
        env_value(&spec, "CADUCEUS_INPUT_PATH"),
        Some(format!("/output/{PREP_INPUT_FILE_NAME}").as_str())
    );
    assert_eq!(env_value(&spec, "CADUCEUS_REPO_PATH"), Some("/mirror"));
    assert_eq!(
        env_value(&spec, "CADUCEUS_RESULT_PATH"),
        Some("/output/worker-result.json")
    );
    assert_eq!(env_value(&spec, "CADUCEUS_WORKTREE_PATH"), Some("/mirror"));
    // The worker key travels exactly once, under its own name;
    // host credential sentinels never appear in any value.
    assert_eq!(
        env_value(&spec, WORKER_LLM_API_KEY_ENV),
        Some(WORKER_KEY_VALUE)
    );
    assert_eq!(env_value(&spec, "CADUCEUS_LLM_API_KEY"), None);
    assert_eq!(env_value(&spec, "GITHUB_TOKEN"), None);
    for (key, value) in spec.environment() {
        assert!(
            !value.contains(HOST_KEY_VALUE),
            "host key leaked into {key}"
        );
        assert!(!value.contains(GH_VALUE), "GH token leaked into {key}");
    }
    // Reserved-key proof at config load: both conditional keys
    // are in the load-time collision set.
    assert!(BINARY_WORKER_ENV_KEYS.contains(&"CADUCEUS_INPUT_PATH"));
    assert!(BINARY_WORKER_ENV_KEYS.contains(&"CADUCEUS_REPO_PATH"));
}

#[test]
fn binary_canonical_writes_win_over_colliding_pass_env() {
    // Even if a colliding pass_env entry somehow resolved, the
    // canonical binary writes are authoritative (D3 step 3):
    // the container can never be pointed at an operator-chosen
    // input/repo path.
    let mut cfg = cfg_binary_stanza();
    cfg.sandbox
        .as_mut()
        .expect("sandbox")
        .pass_env
        .push("CADUCEUS_REPO_PATH".to_string());
    let mut env = parent_env();
    env.insert(
        OsString::from("CADUCEUS_REPO_PATH"),
        OsString::from("/etc/evil"),
    );
    let mirror = mirror_path(&cfg);
    let facts = facts(&cfg, mirror.clone(), true);
    let spec = resolve_with_env(cfg.sandbox(), &facts, &pr_spec(&mirror), &env)
        .expect("binary resolve overwrites collision");
    assert_eq!(env_value(&spec, "CADUCEUS_REPO_PATH"), Some("/mirror"));
}

#[test]
fn binary_allow_list_rejects_unadmitted_mirror_source() {
    let cfg = cfg_binary_stanza();
    // BH-B9: mirror path outside the admitted mirror root.
    let outside = cfg.state_dir.join("not-the-mirror-root").join("repo.git");
    let facts = facts(&cfg, outside.clone(), true);
    let err = resolve_with_env(cfg.sandbox(), &facts, &pr_spec(&outside), &parent_env())
        .expect_err("unadmitted mirror source must reject");
    assert!(
        matches!(err, CaduceusError::OciUndeclaredMount { .. }),
        "undeclared mount, got {err:?}"
    );
}

#[test]
fn binary_mode_rejects_issue_targets() {
    let cfg = cfg_binary_stanza();
    let mirror = mirror_path(&cfg);
    let facts = facts(&cfg, mirror.clone(), true);
    let mut spec_input = pr_spec(&mirror);
    spec_input.target = WorkTarget::Issue(caduceus::executor::IssueWorkTarget {
        key: caduceus::github::issue::IssueKey::parse("owner/repo#9").expect("key"),
        title: "t".to_string(),
        body: "b".to_string(),
        labels: Vec::new(),
        branch_name: "caduceus/owner/repo#9".to_string(),
    });
    let err = resolve_with_env(cfg.sandbox(), &facts, &spec_input, &parent_env())
        .expect_err("binary mode is PR-review only");
    assert!(matches!(err, CaduceusError::OciUndeclaredMount { .. }));
}

#[test]
fn harness_shape_unchanged_when_binary_off() {
    // BH-B2 regression pin: with binary mode off, resolution is
    // byte-identical to the shipped harness shape — RW
    // worktree, shadow, worker command, no conditional keys.
    let cfg = cfg_binary_stanza();
    let root = review_worktrees_root(&cfg.repo_storage_root);
    let worktree = root.join("owner").join("repo").join(RUN_ID);
    let facts = facts(&cfg, worktree.clone(), false);
    let spec = resolve_with_env(cfg.sandbox(), &facts, &pr_spec(&worktree), &parent_env())
        .expect("harness resolve");
    let workspace = spec.workspace_mount();
    assert_eq!(workspace.container_path, Path::new("/workspace"));
    assert!(!workspace.read_only);
    assert!(spec.git_shadow().is_some());
    assert_eq!(
        spec.command(),
        ["python3".to_string(), "bridge.py".to_string()].as_slice()
    );
    assert_eq!(env_value(&spec, "CADUCEUS_INPUT_PATH"), None);
    assert_eq!(env_value(&spec, "CADUCEUS_REPO_PATH"), None);
    assert_eq!(
        env_value(&spec, "CADUCEUS_WORKTREE_PATH"),
        Some("/workspace")
    );
}

#[test]
fn binary_worker_mode_signal_keys_on_oci_executor_model_and_worker_key() {
    let mut cfg = cfg_binary_stanza();
    assert!(
        binary_worker_mode(&cfg),
        "oci + worker key stanza is binary"
    );
    cfg.executor_mode = ExecutorKind::TrustedHost;
    assert!(!binary_worker_mode(&cfg), "trusted host never binary");
    cfg.executor_mode = ExecutorKind::Oci;
    cfg.sandbox.as_mut().expect("sandbox").pass_env = vec!["UNRELATED_API_KEY".to_string()];
    assert!(!binary_worker_mode(&cfg), "harness stanza stays harness");
    cfg.sandbox.as_mut().expect("sandbox").pass_env = vec![WORKER_LLM_API_KEY_ENV.to_string()];
    cfg.sandbox.as_mut().expect("sandbox").model = None;
    assert!(
        !binary_worker_mode(&cfg),
        "worker key alone (no declared sandbox.model) stays harness"
    );
    cfg.sandbox.as_mut().expect("sandbox").pass_env = Vec::new();
    assert!(
        !binary_worker_mode(&cfg),
        "no stanza signal, no binary mode"
    );
}

#[test]
fn resolved_engine_kind_derives_from_single_oci_token() {
    // #728 derive-and-strike: the single stored `oci` engine
    // token selects the OCI layer; binary-worker vs harness
    // is derived from the stanza signal, at the executor
    // seam. There is no distinct `oci_in_process` token.
    let mut cfg = cfg_binary_stanza();
    assert_eq!(resolved_engine_kind(&cfg), "oci (binary worker)");
    cfg.sandbox.as_mut().expect("sandbox").pass_env = vec!["UNRELATED_API_KEY".to_string()];
    assert_eq!(
        resolved_engine_kind(&cfg),
        "oci (harness)",
        "same `oci` token, harness stanza derives harness"
    );
    cfg.executor_mode = ExecutorKind::TrustedHost;
    assert_eq!(resolved_engine_kind(&cfg), "trusted_host");
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("config.yaml");
    std::fs::write(
        &path,
        format!(
            "worker_command: [\"python3\", \"/tmp/worker.py\"]\n\
             state_dir: \"{}/state\"\n\
             reduced_containment_acknowledged: true\n\
             watched_repos: [\"owner/repo\"]\n\
             executor_mode: trusted_host\n\
             auto_review:\n\
             \x20 enabled: true\n\
             \x20 engine: in_process\n",
            dir.path().display()
        ),
    )
    .expect("write config");
    cfg.auto_review = Config::load_from(&path)
        .expect("in_process config loads")
        .auto_review;
    assert_eq!(
        resolved_engine_kind(&cfg),
        "in_process",
        "in-process engine wins first, mirroring review_executed_via_oci"
    );
}
