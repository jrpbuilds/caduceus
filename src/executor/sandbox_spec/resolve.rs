use std::collections::BTreeMap;
use std::ffi::OsString;

use super::environment::resolve_environment;
use super::facts::RuntimeFacts;
use super::helpers::admit_host_paths;
use super::types::{
    assemble_mounts, resolve_identity, FixedSecurityPolicy, ImageRef, NetworkMode, ResourceLimits,
    SandboxSpec, TmpfsMount,
};
use super::validate::{validate_mount_policy, validate_no_host_escalation};
use crate::executor::ExecutorSpec;
use crate::infra::config::SandboxConfig;
use crate::infra::error::CaduceusResult;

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
    let (worktree_norm, output_norm, shadow_norm) = admit_host_paths(runtime, spec)?;
    let (workspace_mount, output_mount, git_shadow) =
        assemble_mounts(runtime, worktree_norm, output_norm, shadow_norm);
    let identity = resolve_identity(sandbox, runtime);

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

    let environment = resolve_environment(sandbox, runtime, spec, parent_env)?;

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
    // renderer emits no `--entrypoint`/args. Binary-worker is
    // the sole production path since P6-4 deleted the
    // config-file worker argv with the host executor; the
    // harness argv survives only as an internal fact so the
    // live-test fixtures can still drive probe commands
    // through resolve/render.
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
