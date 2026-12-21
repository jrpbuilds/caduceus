use std::path::Path;

use super::types::{NetworkMode, SandboxSpec};
use crate::infra::error::{CaduceusError, CaduceusResult};

/// Enforce the writable-surface invariant on a resolved spec:
///
/// - harness shape: exactly two RW host-backed mounts:
///   `/workspace` and `/output`; binary shape (#712): the
///   read-only mirror at the mirror path plus RW `/output`;
/// - the only extra host-backed mount is the `.git` shadow, and it
///   is read-only at `/workspace/.git` (harness shape only);
/// - the tmpfs set is exactly `[/tmp (tmpfs_mb), /dev/shm (shm_mb)]`.
///
/// A violation returns `OciUndeclaredMount`/`OciMountConflict` —
/// structurally this can only fire on a future regression inside
/// `resolve` itself, which is exactly the point.
pub(super) fn validate_mount_policy(spec: &SandboxSpec) -> CaduceusResult<()> {
    // The workspace surface has exactly two legal shapes: the
    // harness read-write worktree at `/workspace`, or the
    // binary-worker read-only bare mirror at the mirror path
    // (#712). `/output` is always the single read-write
    // host-backed surface in binary mode, and one of two in
    // harness mode.
    let workspace_shape_ok = matches!(
        (
            spec.workspace_mount.read_only,
            spec.workspace_mount.container_path.as_path()
        ),
        (false, path) if path == Path::new("/workspace")
    ) || matches!(
        (
            spec.workspace_mount.read_only,
            spec.workspace_mount.container_path.as_path()
        ),
        (true, path) if path == Path::new(crate::executor::oci_tail::CONTAINER_MIRROR_PATH)
    );
    if !workspace_shape_ok {
        return Err(CaduceusError::OciMountConflict {
            detail: format!(
                "the workspace surface must be the read-write worktree at /workspace or \
                 the read-only mirror at {}, but {:?} was declared",
                crate::executor::oci_tail::CONTAINER_MIRROR_PATH,
                spec.workspace_mount
            ),
        });
    }
    let binary_shape = spec.workspace_mount.read_only;
    if spec.output_mount.read_only || spec.output_mount.container_path != Path::new("/output") {
        return Err(CaduceusError::OciMountConflict {
            detail: format!(
                "the output surface must be writable at /output, but {:?} was declared",
                spec.output_mount
            ),
        });
    }

    // The only extra host-backed mount is the read-only `.git` shadow,
    // and only alongside the harness worktree shape — the binary
    // shape mounts the bare mirror itself, shadow meaningless.
    if binary_shape && spec.git_shadow.is_some() {
        return Err(CaduceusError::OciMountConflict {
            detail: "the binary mirror shape must not carry a .git shadow mount".to_string(),
        });
    }
    if let Some(shadow) = &spec.git_shadow {
        if !shadow.read_only {
            return Err(CaduceusError::OciUndeclaredMount {
                path: shadow.host_path.display().to_string(),
            });
        }
        if shadow.container_path != Path::new("/workspace/.git") {
            return Err(CaduceusError::OciMountConflict {
                detail: format!(
                    "the .git shadow must target /workspace/.git, but {:?} was declared",
                    shadow.container_path
                ),
            });
        }
    }

    // Tmpfs set is exactly the two bounded ephemeral surfaces.
    let expected = [
        ("/tmp", spec.resources.tmpfs_mb),
        ("/dev/shm", spec.resources.shm_mb),
    ];
    if spec.tmpfs.len() != expected.len() {
        return Err(CaduceusError::OciMountConflict {
            detail: format!(
                "tmpfs set must be exactly {expected:?}, got {:?}",
                spec.tmpfs
            ),
        });
    }
    for (mount, (target, size_mb)) in spec.tmpfs.iter().zip(expected.iter()) {
        if mount.target != *target || mount.size_mb != *size_mb {
            return Err(CaduceusError::OciMountConflict {
                detail: format!(
                    "tmpfs set must be exactly {expected:?}, got {:?}",
                    spec.tmpfs
                ),
            });
        }
    }

    Ok(())
}

/// Reject host-escalation surfaces on a resolved spec:
///
/// - any host-backed mount (workspace, output, `.git` shadow) whose
///   `host_path` or `container_path` file name is an engine/runtime
///   socket (`docker.sock` / `podman.sock`) — mounting the engine
///   socket is a container-escape primitive;
/// - any network mode outside the closed two-variant allow-list —
///   both [`NetworkMode::None`] (loopback-only) and
///   [`NetworkMode::Unrestricted`] (the engine's default isolated
///   bridge, NAT'd egress) preserve the
///   host-namespace-never-joined invariant; the exhaustive `match`
///   trips at compile time if a host-representing variant is ever
///   added without re-review.
///
/// `--device` and `--pid/--ipc/--uts=host` are denied *structurally*:
/// [`SandboxSpec`] has no field that could express them and the
/// renderer never emits those tokens; the golden renderer tests pin
/// their absence.
pub fn validate_no_host_escalation(spec: &SandboxSpec) -> CaduceusResult<()> {
    for (label, mount) in [
        ("workspace", spec.workspace_mount()),
        ("output", spec.output_mount()),
    ] {
        for path in [&mount.host_path, &mount.container_path] {
            if is_engine_socket_path(path) {
                return Err(CaduceusError::OciMountConflict {
                    detail: format!(
                        "the {label} mount must not target an engine/runtime \
                         socket path: {}",
                        path.display()
                    ),
                });
            }
        }
    }
    if let Some(shadow) = spec.git_shadow() {
        for path in [&shadow.host_path, &shadow.container_path] {
            if is_engine_socket_path(path) {
                return Err(CaduceusError::OciMountConflict {
                    detail: format!(
                        "the .git shadow mount must not target an \
                         engine/runtime socket path: {}",
                        path.display()
                    ),
                });
            }
        }
    }
    // Both network modes keep the host network namespace out of
    // reach: `None` is loopback-only; `Unrestricted` is the engine's
    // default isolated bridge (NAT'd outbound egress, never host).
    // The match is exhaustive over the closed enum, so a hypothetical
    // future host-representing variant fails to compile here until
    // this guard is deliberately re-reviewed (SAN-NET-4).
    match spec.network() {
        NetworkMode::None | NetworkMode::Unrestricted => {}
    }
    Ok(())
}

/// True when *path*'s file name is the Docker or Podman engine
/// socket. `pub` for testability from `tests/` per the
/// no-inline-tests rule.
pub fn is_engine_socket_path(path: &Path) -> bool {
    matches!(
        path.file_name().and_then(|s| s.to_str()),
        Some("docker.sock") | Some("podman.sock")
    )
}
