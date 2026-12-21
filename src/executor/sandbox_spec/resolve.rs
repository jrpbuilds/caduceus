use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

use super::environment::{
    normalize_canonical_value, CONDITIONAL_ENV_KEYS, HOST_LLM_API_KEY_ENV, WORKER_LLM_API_KEY_ENV,
};
use super::facts::RuntimeFacts;
use super::helpers::{check_disjoint, lexical_normalize};
use super::types::{
    select_git_shadow, EngineMode, FixedSecurityPolicy, ImageRef, MountSpec, NetworkMode,
    ResolvedIdentity, ResourceLimits, SandboxEngine, SandboxSpec, TmpfsMount,
};
use super::validate::{validate_mount_policy, validate_no_host_escalation};
use crate::executor::ExecutorSpec;
use crate::infra::config::SandboxConfig;
use crate::infra::error::{CaduceusError, CaduceusResult};
use crate::worker::worker_contract::{
    denied_name, validate_pr_env, CONTAINER_OUTPUT_PATH, CONTAINER_WORKSPACE_PATH,
    WORKER_RESULT_FILE,
};

// ---------------------------------------------------------------------------
// Resolution step
// ---------------------------------------------------------------------------

/// Resolve a [`SandboxConfig`] plus runtime facts into a closed
/// [`SandboxSpec`].
///
/// This is a pure function: it reads only the sandbox configuration,
/// the probed runtime facts, and the executor spec. It performs no
/// I/O and no subprocess calls; the argv renderer and the lifecycle
/// runner consume its output. The only environment access is the
/// `pass_env` filter below (spec R4).
pub fn resolve(
    sandbox: &SandboxConfig,
    runtime: &RuntimeFacts,
    spec: &ExecutorSpec,
) -> CaduceusResult<SandboxSpec> {
    let parent_env: BTreeMap<OsString, OsString> = std::env::vars_os().collect();
    resolve_with_env(sandbox, runtime, spec, &parent_env)
}

/// [`resolve`] with an injected parent-environment map
/// (`BTreeMap<OsString, OsString>`): the `pass_env` filter consults
/// ONLY this map — never `std::env` — so resolution is deterministic
/// and directly testable (spec R3; design D3).
pub fn resolve_with_env(
    sandbox: &SandboxConfig,
    runtime: &RuntimeFacts,
    spec: &ExecutorSpec,
    parent_env: &BTreeMap<OsString, OsString>,
) -> CaduceusResult<SandboxSpec> {
    // 1. Lexically normalize every declared path so containment can
    //    be checked without filesystem access (resolve is pure).
    let undeclared = |p: &Path| CaduceusError::OciUndeclaredMount {
        path: p.display().to_string(),
    };
    let workdir_base_norm = lexical_normalize(&runtime.workdir_base).ok_or_else(|| {
        CaduceusError::OciUndeclaredMount {
            path: runtime.workdir_base.display().to_string(),
        }
    })?;
    let state_dir_norm =
        lexical_normalize(&runtime.state_dir).ok_or_else(|| undeclared(&runtime.state_dir))?;
    let worktree_norm =
        lexical_normalize(&runtime.worktree).ok_or_else(|| undeclared(&runtime.worktree))?;
    let output_norm =
        lexical_normalize(&runtime.output_dir).ok_or_else(|| undeclared(&runtime.output_dir))?;
    let shadow_norm = lexical_normalize(&runtime.git_shadow_host)
        .ok_or_else(|| undeclared(&runtime.git_shadow_host))?;

    // 2. Cross-root containment policy. Checked before the per-root
    //    allow-list so the double-RW conflict stays the reported
    //    failure when paths overlap.
    //
    //    2a. The daemon state directory must not live inside the
    //        worktree root — a misconfigured `state_dir` under
    //        `workdir_base` would put the daemon-owned `/output` and
    //        `.git` shadow surfaces inside the tree the worker can
    //        traverse via other runs' worktrees.
    if state_dir_norm.starts_with(&workdir_base_norm) {
        return Err(CaduceusError::OciMountConflict {
            detail: format!(
                "state_dir {} must not be inside workdir_base {} (the \
                 daemon-owned /output and .git shadow surfaces would live \
                 inside the worker-visible tree)",
                state_dir_norm.display(),
                workdir_base_norm.display(),
            ),
        });
    }

    //    2b. The three daemon-declared host paths must be pairwise
    //        disjoint — the old double-RW mount bug (same host path
    //        at two container paths) is rejected in every pairing.
    check_disjoint(&worktree_norm, &output_norm, "worktree", "output_dir")?;
    check_disjoint(&worktree_norm, &shadow_norm, "worktree", "git_shadow_host")?;
    check_disjoint(&output_norm, &shadow_norm, "output_dir", "git_shadow_host")?;

    // 3. Host-path allow-list — target-aware:
    //    - Issue runs: the worktree lives under `workdir_base`
    //      (unchanged, byte-identical behaviour).
    //    - PR review runs: the worktree lives under the
    //      review-worktree root ONLY (`<repo_storage_root>/worktrees/
    //      review/...`, created by `create_review` there and nowhere
    //      else). PR runs may NOT use the issue root.
    //    The daemon-owned output dir and `.git` shadow always live
    //    under the daemon state directory.
    let worktree_admitted = if runtime.binary_worker {
        // Binary-worker PR runs mount the bare mirror read-only:
        // the host path is admitted ONLY under the mirror root
        // or the fork-quarantine root (fork PRs mount the
        // quarantine clone), and the mode is meaningless for
        // issue targets.
        matches!(spec.target, crate::executor::WorkTarget::PullRequest(_))
            && [
                runtime.mirror_root.as_ref(),
                runtime.quarantine_root.as_ref(),
            ]
            .into_iter()
            .flatten()
            .any(|root| {
                lexical_normalize(root)
                    .is_some_and(|root_norm| worktree_norm.starts_with(&root_norm))
            })
    } else {
        match (&spec.target, &runtime.review_worktree_root) {
            (crate::executor::WorkTarget::Issue(_), _) => {
                worktree_norm.starts_with(&workdir_base_norm)
            }
            (crate::executor::WorkTarget::PullRequest(_), Some(root)) => {
                match lexical_normalize(root) {
                    Some(root_norm) => worktree_norm.starts_with(&root_norm),
                    None => false,
                }
            }
            (crate::executor::WorkTarget::PullRequest(_), None) => false,
        }
    };
    if !worktree_admitted {
        return Err(undeclared(&runtime.worktree));
    }
    if !output_norm.starts_with(&state_dir_norm) {
        return Err(undeclared(&runtime.output_dir));
    }
    if !shadow_norm.starts_with(&state_dir_norm) {
        return Err(undeclared(&runtime.git_shadow_host));
    }

    // 4. Mounts — exactly one workspace mount and one output mount,
    //    with fixed canonical container paths, plus the optional
    //    read-only `.git` shadow at `/workspace/.git`.
    // Binary-worker mode swaps the read-write worktree surface
    // for the read-only bare mirror at the mirror container
    // path (identical `RepoTools` behaviour in-container); the
    // `.git` shadow is a harness-worktree concept and never
    // mounts alongside the mirror.
    let (workspace_mount, git_shadow) = if runtime.binary_worker {
        (
            MountSpec {
                host_path: worktree_norm,
                container_path: PathBuf::from(crate::executor::oci_tail::CONTAINER_MIRROR_PATH),
                read_only: true,
            },
            None,
        )
    } else {
        (
            MountSpec {
                host_path: worktree_norm,
                container_path: PathBuf::from(CONTAINER_WORKSPACE_PATH),
                read_only: false,
            },
            select_git_shadow(runtime.git_shadow_kind, &shadow_norm),
        )
    };
    let output_mount = MountSpec {
        host_path: output_norm,
        container_path: PathBuf::from(CONTAINER_OUTPUT_PATH),
        read_only: false,
    };

    // 5. Identity — the closed 4-case matrix over
    //    (engine, engine_mode). `uid`/`gid` are always the probed
    //    worktree-owner facts; there is deliberately no fallback to
    //    a hard-coded identity.
    let identity = match (sandbox.engine, runtime.engine_mode) {
        (SandboxEngine::Docker, EngineMode::Rootful) => ResolvedIdentity {
            uid: runtime.worktree_uid,
            gid: runtime.worktree_gid,
            emit_user: true,
            userns: None,
        },
        // Container root maps to the unprivileged engine user via the
        // rootless user namespace; no `--user` is emitted.
        (SandboxEngine::Docker, EngineMode::Rootless) => ResolvedIdentity {
            uid: runtime.worktree_uid,
            gid: runtime.worktree_gid,
            emit_user: false,
            userns: None,
        },
        // In-container uid/gid = the user invoking Podman = the
        // daemon user = the worktree owner (the daemon created the
        // worktree). Plain `keep-id` — no uid=/gid= mapping, which is
        // what removed the hard-coded 1000 mapping.
        (SandboxEngine::Podman, EngineMode::Rootless) => ResolvedIdentity {
            uid: runtime.worktree_uid,
            gid: runtime.worktree_gid,
            emit_user: false,
            userns: Some("keep-id"),
        },
        (SandboxEngine::Podman, EngineMode::Rootful) => ResolvedIdentity {
            uid: runtime.worktree_uid,
            gid: runtime.worktree_gid,
            emit_user: true,
            userns: None,
        },
    };

    // 6. Image — reject non-digest-pinned references.
    let image = ImageRef::new(&sandbox.image)?;

    // 7. Resources — mapped 1:1 from SandboxResources.
    let resources = ResourceLimits {
        cpus: sandbox.resources.cpus,
        memory_mb: sandbox.resources.memory_mb,
        pids: sandbox.resources.pids,
        tmpfs_mb: sandbox.resources.tmpfs_mb,
        shm_mb: sandbox.resources.shm_mb,
    };

    // 9. Network — sourced from `sandbox.network` through the single
    //     `SandboxNetwork → NetworkMode` conversion. `None` renders
    //     `--network none` (loopback-only); `Unrestricted` renders the
    //     engine's default isolated bridge (NAT'd egress) — host
    //     networking is structurally unrepresentable either way.
    let network = NetworkMode::from(sandbox.network);

    // 10. Environment — frozen sources: the resolved
    //     `sandbox.pass_env` entries, the canonical `CADUCEUS_*`
    //     set, the two compat values, and (only when declared)
    //     the conditional declarative model keys (slice 1, #710).
    //     Stored as a sorted map so the env-file byte layout is
    //     deterministic.
    //
    //     `pass_env` resolution (spec R4, FROZEN v1): each entry is
    //     an EXACT daemon-environment variable name. PRESENT ⇒ its
    //     value is included; ABSENT ⇒ a typed error FAILS the run
    //     BEFORE container create — never warn-and-skip. One
    //     deliberate exception: an unset (or empty) worker key
    //     entry copies the host `CADUCEUS_LLM_API_KEY` value into
    //     the worker slot (host-key reuse, operator direction) —
    //     the copied value is emitted under the worker name only
    //     and passes the same validation below. The shared
    //     `denied_name` authority is re-applied defensively here
    //     (a denied name is refused regardless of presence), and
    //     values must be valid UTF-8 free of `\n`/`\r` because the
    //     OCI env file is line-based. Error messages carry the
    //     variable NAME only — never its value.
    let mut environment: BTreeMap<String, String> = BTreeMap::new();
    for name in &sandbox.pass_env {
        let name_os = OsStr::new(name.as_str());
        if denied_name(name_os) {
            return Err(CaduceusError::Config(format!(
                "sandbox.pass_env entry {name:?} is a denied credential or \
                 daemon-internal name"
            )));
        }
        // Host-key reuse for the worker slot: a set (non-empty)
        // worker value always wins; when it is unset or empty,
        // copy the host key value instead. Empty counts as unset
        // here only — an empty value for any other entry keeps
        // the frozen PRESENT semantics below. Both-absent fails
        // loud naming both source names, never a value.
        let value = if name == WORKER_LLM_API_KEY_ENV {
            match parent_env.get(name_os).filter(|value| !value.is_empty()) {
                Some(value) => value,
                None => match parent_env
                    .get(OsStr::new(HOST_LLM_API_KEY_ENV))
                    .filter(|value| !value.is_empty())
                {
                    Some(value) => value,
                    None => {
                        return Err(CaduceusError::Config(format!(
                            "sandbox.pass_env name {name} not present in daemon \
                             environment (set CADUCEUS_WORKER_LLM_API_KEY, or \
                             CADUCEUS_LLM_API_KEY to reuse the host key)"
                        )));
                    }
                },
            }
        } else {
            match parent_env.get(name_os) {
                Some(value) => value,
                None => {
                    return Err(CaduceusError::Config(format!(
                        "sandbox.pass_env name {name} not present in daemon environment"
                    )));
                }
            }
        };
        let value = value.to_str().ok_or_else(|| {
            CaduceusError::Config(format!(
                "sandbox.pass_env name {name} is not valid UTF-8 in the \
                 daemon environment"
            ))
        })?;
        if value.contains('\n') || value.contains('\r') {
            return Err(CaduceusError::Config(format!(
                "sandbox.pass_env name {name} contains a newline and cannot \
                 be transported in the OCI env file"
            )));
        }
        // Resolved entries go in first; the canonical + compat writes
        // below are authoritative even if a reserved-key collision
        // somehow bypassed config validation (design D3 step 3).
        environment.insert(name.clone(), value.to_string());
    }

    //     The canonical `CADUCEUS_*` set carries CONTAINER-side path
    //     values so host paths never leak into the container
    //     environment. Value formatting mirrors the
    //     canonical layer of `worker_contract::sanitized_env`; only
    //     `CADUCEUS_WORKTREE_PATH` and `CADUCEUS_RESULT_PATH` are
    //     substituted for their container paths — every other
    //     canonical variable carries the same value as TrustedHost.
    //     No credential variable is ever emitted here.
    //
    //     Canonical values are newline-normalized (below) because the
    //     OCI env file is line-based and GitHub issue titles/bodies
    //     are routinely multi-line: normalization lets every real
    //     issue resolve and run instead of failing pre-create. The
    //     full multi-line content still reaches the worker verbatim
    //     through the prompt file written into the worktree
    //     (`write_prompt`). Operator `pass_env` values are NOT
    //     normalized — a newline-bearing one fails closed above
    //     (design D3).
    //     Issue arm: the historical 10-name canonical contract
    //     byte-for-byte (including the OCI-only compat
    //     `CADUCEUS_ISSUE_ID`); PR arm: the `pr` mode marker plus
    //     the four `CADUCEUS_PR_*` values. The
    //     `caduceus.issue_id` *label* carries the target identity on
    //     both arms.
    let canonical: Vec<(String, String)> = match &spec.target {
        crate::executor::WorkTarget::Issue(issue) => {
            let labels_json = serde_json::to_string(&issue.labels)
                .map_err(|err| CaduceusError::Config(format!("labels JSON serialise: {err}")))?;
            let issue_canonical: Vec<(String, String)> = vec![
                ("CADUCEUS_RUN_ID".to_string(), runtime.run_id.clone()),
                ("CADUCEUS_ISSUE_ID".to_string(), runtime.target.clone()),
                (
                    "CADUCEUS_ISSUE_NUMBER".to_string(),
                    issue.key.number.to_string(),
                ),
                (
                    "CADUCEUS_ISSUE_REPO".to_string(),
                    format!("{}/{}", issue.key.owner, issue.key.repo),
                ),
                ("CADUCEUS_ISSUE_TITLE".to_string(), issue.title.clone()),
                ("CADUCEUS_ISSUE_BODY".to_string(), issue.body.clone()),
                (
                    "CADUCEUS_ISSUE_LABELS_JSON".to_string(),
                    labels_json.clone(),
                ),
                (
                    "CADUCEUS_CONTEXT_JSON".to_string(),
                    spec.context_json.clone(),
                ),
                (
                    "CADUCEUS_BRANCH_NAME".to_string(),
                    issue.branch_name.clone(),
                ),
                (
                    "CADUCEUS_WORKTREE_PATH".to_string(),
                    CONTAINER_WORKSPACE_PATH.to_string(),
                ),
                (
                    "CADUCEUS_RESULT_PATH".to_string(),
                    format!("{CONTAINER_OUTPUT_PATH}/{WORKER_RESULT_FILE}"),
                ),
            ];
            issue_canonical
        }
        crate::executor::WorkTarget::PullRequest(pr) => {
            validate_pr_env(pr)?;
            let pr_canonical: Vec<(String, String)> = vec![
                ("CADUCEUS_RUN_ID".to_string(), runtime.run_id.clone()),
                ("CADUCEUS_WORK_TARGET".to_string(), "pr".to_string()),
                (
                    "CADUCEUS_PR_NUMBER".to_string(),
                    pr.pull_request.to_string(),
                ),
                ("CADUCEUS_PR_REPO".to_string(), pr.repository.full_name()),
                ("CADUCEUS_PR_BASE_SHA".to_string(), pr.base_sha.clone()),
                ("CADUCEUS_PR_HEAD_SHA".to_string(), pr.head_sha.clone()),
                (
                    "CADUCEUS_CONTEXT_JSON".to_string(),
                    spec.context_json.clone(),
                ),
                (
                    "CADUCEUS_WORKTREE_PATH".to_string(),
                    if runtime.binary_worker {
                        crate::executor::oci_tail::CONTAINER_MIRROR_PATH.to_string()
                    } else {
                        CONTAINER_WORKSPACE_PATH.to_string()
                    },
                ),
                (
                    "CADUCEUS_RESULT_PATH".to_string(),
                    format!("{CONTAINER_OUTPUT_PATH}/{WORKER_RESULT_FILE}"),
                ),
            ];
            pr_canonical
        }
    };
    for (key, value) in canonical {
        environment.insert(key, normalize_canonical_value(&value));
    }
    // Binary-worker conditional keys (authoritative over any
    // colliding `pass_env` entry, D3 step 3): where the host
    // tail wrote the prep input envelope and where the
    // read-only mirror is mounted. Harness resolutions never
    // emit either key.
    if runtime.binary_worker {
        environment.insert(
            "CADUCEUS_INPUT_PATH".to_string(),
            format!(
                "{CONTAINER_OUTPUT_PATH}/{}",
                crate::executor::oci_tail::PREP_INPUT_FILE_NAME
            ),
        );
        environment.insert(
            "CADUCEUS_REPO_PATH".to_string(),
            crate::executor::oci_tail::CONTAINER_MIRROR_PATH.to_string(),
        );
    }
    // Two compat values, always present (frozen contract): the
    // container rootfs is read-only with a bounded tmpfs at `/tmp`.
    for (key, value) in [("HOME", "/tmp"), ("TMPDIR", "/tmp")] {
        environment.insert(key.to_string(), value.to_string());
    }
    // Conditional declarative keys (slice 1, #710): emitted from
    // `sandbox:` config only, never inherited env. Declared ⇒ the
    // config value (already trimmed/validated at load; otherwise
    // verbatim — no normalization). Undeclared ⇒ remove the name
    // so neither a `pass_env` residue nor daemon-env inheritance
    // can shadow the declaration state.
    let declared_values: [&Option<String>; CONDITIONAL_ENV_KEYS.len()] =
        [&sandbox.model, &sandbox.base_url, &sandbox.verifier_model];
    for (key, declared) in CONDITIONAL_ENV_KEYS
        .iter()
        .copied()
        .zip(declared_values.iter())
    {
        match declared {
            Some(value) => {
                environment.insert(key.to_string(), value.clone());
            }
            None => {
                environment.remove(key);
            }
        }
    }
    let environment: Vec<(String, String)> = environment.into_iter().collect();

    // 11. Tmpfs — bounded ephemeral surfaces only: `/tmp` sized from
    //     `resources.tmpfs_mb` and `/dev/shm` sized from
    //     `resources.shm_mb` (replacing the standalone `--shm-size`
    //     flag, which sized the same mount redundantly).
    let tmpfs = vec![
        TmpfsMount {
            target: "/tmp".to_string(),
            size_mb: sandbox.resources.tmpfs_mb,
        },
        TmpfsMount {
            target: "/dev/shm".to_string(),
            size_mb: sandbox.resources.shm_mb,
        },
    ];

    // 12. Labels — fixed order.
    let labels = crate::executor::sandbox_renderer::render_labels(
        &runtime.daemon_id,
        &runtime.run_id,
        &runtime.target,
    );

    // 13. Command — worker argv. Binary-worker mode runs the
    // image's own exec-form entrypoint (`caduceus worker-run`,
    // slice 4), so the resolved command is empty and the
    // renderer emits no `--entrypoint`/args — the stanza's
    // `worker_command` (the harness argv) is never consulted.
    let command = if runtime.binary_worker {
        Vec::new()
    } else {
        runtime.worker_command.clone()
    };

    // 14. Name — container name == run_id.
    let name = runtime.run_id.clone();

    let spec = SandboxSpec::new(
        name,
        image,
        command,
        identity,
        workspace_mount,
        output_mount,
        git_shadow,
        tmpfs,
        environment,
        resources,
        network,
        FixedSecurityPolicy,
        labels,
    );

    // 15. Writable-surface invariant — enforced where the closed spec
    //     is built, so an extra writable host-backed mount can only
    //     ever be a future regression caught at resolution time.
    validate_mount_policy(&spec)?;

    // 16. Host-escalation tripwire (defense in depth): no engine
    //     socket mount may ever appear on a resolved spec, and the
    //     network mode is re-checked against the closed two-mode
    //     allow-list — the host network namespace is never joined,
    //     structurally, on every path.
    validate_no_host_escalation(&spec)?;

    Ok(spec)
}
