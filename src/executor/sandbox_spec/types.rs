use std::ops::Deref;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::facts::RuntimeFacts;
use crate::infra::config::{SandboxConfig, SandboxNetwork};
use crate::infra::error::{CaduceusError, CaduceusResult};
use crate::worker::worker_contract::{CONTAINER_OUTPUT_PATH, CONTAINER_WORKSPACE_PATH};

// ---------------------------------------------------------------------------
// Public types
// ---------------------------------------------------------------------------

/// Which OCI CLI engine the argv is being built for.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SandboxEngine {
    #[default]
    Docker,
    Podman,
}

impl SandboxEngine {
    /// CLI binary invoked for this engine.
    pub fn binary_name(&self) -> &'static str {
        match self {
            Self::Docker => "docker",
            Self::Podman => "podman",
        }
    }

    /// Determine the engine from the binary name.
    pub fn from_binary_name(name: &str) -> Self {
        let file_name = Path::new(name)
            .file_name()
            .map(|s| s.to_string_lossy())
            .unwrap_or_default();
        if file_name == "podman" {
            SandboxEngine::Podman
        } else {
            SandboxEngine::Docker
        }
    }
}

/// Rootful vs rootless engine mode, detected by the pre-flight
/// engine probe (`engine_probe`) and carried in [`RuntimeFacts`].
///
/// `resolve` stays pure: the mode is a fact gathered outside it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EngineMode {
    /// Engine runs with host root privileges (Docker daemon as root,
    /// Podman invoked by root).
    Rootful,
    /// Engine runs unprivileged (Docker rootless, Podman rootless):
    /// container root maps to the unprivileged engine user via a
    /// user namespace.
    Rootless,
}

/// What `.git` is on the host worktree, probed by the pre-flight
/// step and carried in [`RuntimeFacts`]. Determines the daemon-owned
/// `.git` shadow form (see [`select_git_shadow`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GitShadowKind {
    /// `.git` is a regular file or symlink (the `gitdir:` pointer
    /// file of a linked worktree).
    File,
    /// `.git` is a directory (a normal checkout).
    Dir,
    /// `.git` does not exist.
    Absent,
}

/// Digest-pinned image reference. The only constructor (module-private
/// [`ImageRef::new`]) rejects any reference without `@sha256:`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImageRef(String);

impl ImageRef {
    /// Module-tree-private constructor — only accessible from within
    /// the `sandbox_spec` module tree (in practice, by `resolve`).
    /// Rejects any reference without `@sha256:`.
    pub(super) fn new(reference: &str) -> CaduceusResult<Self> {
        if !reference.contains("@sha256:") {
            return Err(CaduceusError::OciImageNotDigestPinned {
                reference: reference.to_string(),
            });
        }
        Ok(Self(reference.to_string()))
    }
}

impl Deref for ImageRef {
    type Target = str;
    fn deref(&self) -> &str {
        &self.0
    }
}

impl AsRef<str> for ImageRef {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

/// Resolved container runtime identity, computed by [`crate::executor::sandbox_spec::resolve`]
/// from the `(engine, engine_mode, worktree-owner uid/gid)` matrix.
///
/// * `uid`/`gid` are the worktree owner's ids as probed by the
///   pre-flight step — never a hard-coded constant.
/// * `emit_user` selects whether the renderer emits
///   `--user <uid>:<gid>` (rootful modes) or nothing (rootless
///   modes, where the engine's user namespace already maps the
///   in-container identity to the engine user).
/// * `userns` carries the only supported user-namespace flag value,
///   `Some("keep-id")` for Podman rootless.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ResolvedIdentity {
    pub uid: u32,
    pub gid: u32,
    pub emit_user: bool,
    pub userns: Option<&'static str>,
}

/// SELinux relabel treatment for a bind mount, rendered by the
/// sandbox renderer as the `:Z` / `:z` mount option. Both engines
/// accept and ignore either option on non-SELinux hosts, so the
/// renderer emits it unconditionally.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MountLabel {
    /// Private relabel (`:Z`): the host tree is per-run and mounted
    /// by exactly one container, so it takes that container's
    /// private MCS label.
    #[default]
    Private,
    /// Shared relabel (`:z`): the host tree is daemon-owned and
    /// used concurrently (the binary-worker bare mirror — host git
    /// and overlapping containers all read it). A private label
    /// would deny the other users and force a recursive relabel
    /// of the whole tree on every run.
    Shared,
}

/// A single bind-mount declaration for a container.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MountSpec {
    pub host_path: PathBuf,
    pub container_path: PathBuf,
    pub read_only: bool,
    pub selinux_label: MountLabel,
}

/// A tmpfs mount declaration.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TmpfsMount {
    pub target: String,
    pub size_mb: u64,
}

/// Network isolation mode for the container — a closed two-variant
/// enum.
///
/// `None` renders `--network none` (loopback-only). `Unrestricted`
/// renders the engine's default isolated bridge (`--network bridge`
/// on both Docker and Podman): NAT'd outbound egress with **no** host
/// namespace joining — it is **not** host networking. Host networking
/// is structurally unrepresentable: no variant can ever produce
/// `--network host`, and the exhaustive matches in the renderer and
/// in [`crate::executor::sandbox_spec::validate_no_host_escalation`] force a deliberate dual edit
/// before any third mode can exist.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum NetworkMode {
    /// `--network none` — no network access (the default).
    #[default]
    None,
    /// The engine's default isolated bridge (`--network bridge`) —
    /// NAT'd outbound egress, never host networking.
    Unrestricted,
}

/// The single conversion site between the config layer
/// (`SandboxNetwork`) and the spec layer ([`NetworkMode`]).
/// Exhaustive by construction: a new `SandboxNetwork` variant breaks
/// this build until the spec-layer mapping is deliberately extended.
impl From<SandboxNetwork> for NetworkMode {
    fn from(value: SandboxNetwork) -> Self {
        match value {
            SandboxNetwork::None => Self::None,
            SandboxNetwork::Unrestricted => Self::Unrestricted,
        }
    }
}

/// Resource limits mapped from [`SandboxResources`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ResourceLimits {
    pub cpus: f64,
    pub memory_mb: u64,
    pub pids: u64,
    pub tmpfs_mb: u64,
    pub shm_mb: u64,
}

/// Fixed security policy — always present, no configuration surface.
/// The renderer unconditionally emits `--cap-drop ALL`,
/// `--security-opt no-new-privileges`, and `--read-only` from the
/// existence of this type.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FixedSecurityPolicy;

/// The closed typed intermediate representation for an OCI `create` argv.
///
/// Construction is only possible via [`crate::executor::sandbox_spec::resolve`] — no public
/// constructor, no `Default`, no builder. Every mandatory control
/// is a total (non-`Option`) field.
///
/// `Debug` is a manual impl (not derived): `environment` is rendered
/// as the sorted KEY list only — never the values — so a spec dumped
/// through `Debug` (logs, panic messages, test failures) cannot leak
/// resolved `pass_env` values or canonical content (spec R6).
#[derive(Clone)]
pub struct SandboxSpec {
    pub(super) name: String,
    pub(super) image: ImageRef,
    pub(super) command: Vec<String>,
    pub(super) identity: ResolvedIdentity,
    pub(super) workspace_mount: MountSpec,
    pub(super) output_mount: MountSpec,
    pub(super) git_shadow: Option<MountSpec>,
    pub(super) tmpfs: Vec<TmpfsMount>,
    pub(super) environment: Vec<(String, String)>,
    pub(super) resources: ResourceLimits,
    pub(super) network: NetworkMode,
    pub(super) security: FixedSecurityPolicy,
    pub(super) labels: Vec<(String, String)>,
}

impl std::fmt::Debug for SandboxSpec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // `environment` renders as the sorted key list only; resolved
        // values never reach `Debug` output (spec R6).
        let env_keys: Vec<&str> = self
            .environment
            .iter()
            .map(|(key, _)| key.as_str())
            .collect();
        f.debug_struct("SandboxSpec")
            .field("name", &self.name)
            .field("image", &self.image)
            .field("command", &self.command)
            .field("identity", &self.identity)
            .field("workspace_mount", &self.workspace_mount)
            .field("output_mount", &self.output_mount)
            .field("git_shadow", &self.git_shadow)
            .field("tmpfs", &self.tmpfs)
            .field("environment", &env_keys)
            .field("resources", &self.resources)
            .field("network", &self.network)
            .field("security", &self.security)
            .field("labels", &self.labels)
            .finish()
    }
}

// --- SandboxSpec accessors ------------------------------------------------

impl SandboxSpec {
    /// Container name (= run_id).
    pub fn name(&self) -> &str {
        &self.name
    }
    /// Digest-pinned image reference.
    pub fn image(&self) -> &ImageRef {
        &self.image
    }
    /// The configured digest-pinned image reference as a plain string.
    pub fn image_ref(&self) -> &str {
        self.image.as_ref()
    }
    /// Worker command argv.
    pub fn command(&self) -> &[String] {
        &self.command
    }
    /// Resolved identity (uid/gid).
    pub fn identity(&self) -> ResolvedIdentity {
        self.identity
    }
    /// The single workspace mount (host → `/workspace`).
    pub fn workspace_mount(&self) -> &MountSpec {
        &self.workspace_mount
    }
    /// The single output mount (host → `/output`).
    pub fn output_mount(&self) -> &MountSpec {
        &self.output_mount
    }
    /// The optional daemon-owned `.git` shadow mount (host →
    /// `/workspace/.git`, read-only). `None` when the host worktree
    /// has no `.git` entry at all.
    pub fn git_shadow(&self) -> Option<&MountSpec> {
        self.git_shadow.as_ref()
    }
    /// Tmpfs mounts (ordered).
    pub fn tmpfs(&self) -> &[TmpfsMount] {
        &self.tmpfs
    }
    /// Environment entries, sorted by key. `resolve_with_env`
    /// guarantees the full canonical `CADUCEUS_*` set (run, issue,
    /// context, branch, and the container-side worktree/result
    /// paths), the two compat values (`HOME`/`TMPDIR`), the
    /// resolved `sandbox.pass_env` entries, and — only when the
    /// matching `sandbox:` field is declared — the conditional
    /// declarative model keys (slice 1, #710); nothing else.
    pub fn environment(&self) -> &[(String, String)] {
        &self.environment
    }
    /// Resource limits.
    pub fn resources(&self) -> ResourceLimits {
        self.resources
    }
    /// Network mode.
    pub fn network(&self) -> NetworkMode {
        self.network
    }
    /// Fixed security policy (unit type — always present).
    pub fn security(&self) -> FixedSecurityPolicy {
        self.security
    }
    /// Labels (ordered: daemon_id, run_id, issue_id).
    pub fn labels(&self) -> &[(String, String)] {
        &self.labels
    }
}

// --- Module-tree-private constructor ---------------------------------------

impl SandboxSpec {
    /// Module-tree-private constructor. Only callable from within
    /// the `sandbox_spec` module tree (in practice, by
    /// [`crate::executor::sandbox_spec::resolve`]).
    #[allow(clippy::too_many_arguments)]
    pub(super) fn new(
        name: String,
        image: ImageRef,
        command: Vec<String>,
        identity: ResolvedIdentity,
        workspace_mount: MountSpec,
        output_mount: MountSpec,
        git_shadow: Option<MountSpec>,
        tmpfs: Vec<TmpfsMount>,
        environment: Vec<(String, String)>,
        resources: ResourceLimits,
        network: NetworkMode,
        security: FixedSecurityPolicy,
        labels: Vec<(String, String)>,
    ) -> Self {
        Self {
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
            security,
            labels,
        }
    }
}

/// Type-aware `.git` shadow selection: `File` and `Dir` both yield a
/// single read-only mount of the daemon-owned shadow artifact at
/// `/workspace/.git`; `Absent` yields no shadow (the repo is
/// unaffected). The kind only affects what the pre-flight creates on
/// the host — the mount shape is uniform so both engines use one
/// `-v …:ro` mechanism.
///
/// Pure — unit-testable without I/O.
pub fn select_git_shadow(kind: GitShadowKind, shadow_host: &Path) -> Option<MountSpec> {
    match kind {
        GitShadowKind::File | GitShadowKind::Dir => Some(MountSpec {
            host_path: shadow_host.to_path_buf(),
            container_path: PathBuf::from("/workspace/.git"),
            read_only: true,
            selinux_label: MountLabel::Private,
        }),
        GitShadowKind::Absent => None,
    }
}

// --- Mount/identity assembly for `resolve` ---------------------------

/// Step 4 of `resolve_with_env`: assemble the workspace, output,
/// and optional `.git` shadow mounts from the admitted normalized
/// host paths. Returns `(workspace_mount, output_mount, git_shadow)`.
pub(super) fn assemble_mounts(
    runtime: &RuntimeFacts,
    worktree_norm: PathBuf,
    output_norm: PathBuf,
    shadow_norm: PathBuf,
) -> (MountSpec, MountSpec, Option<MountSpec>) {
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
                selinux_label: MountLabel::Shared,
            },
            None,
        )
    } else {
        (
            MountSpec {
                host_path: worktree_norm,
                container_path: PathBuf::from(CONTAINER_WORKSPACE_PATH),
                read_only: false,
                selinux_label: MountLabel::Private,
            },
            select_git_shadow(runtime.git_shadow_kind, &shadow_norm),
        )
    };
    let output_mount = MountSpec {
        host_path: output_norm,
        container_path: PathBuf::from(CONTAINER_OUTPUT_PATH),
        read_only: false,
        selinux_label: MountLabel::Private,
    };
    (workspace_mount, output_mount, git_shadow)
}

/// Step 5 of `resolve_with_env`: resolve the container identity
/// from the closed `(engine, engine_mode)` matrix over the probed
/// worktree-owner uid/gid facts.
pub(super) fn resolve_identity(
    sandbox: &SandboxConfig,
    runtime: &RuntimeFacts,
) -> ResolvedIdentity {
    // 5. Identity — the closed 4-case matrix over
    //    (engine, engine_mode). `uid`/`gid` are always the probed
    //    worktree-owner facts; there is deliberately no fallback to
    //    a hard-coded identity.
    match (sandbox.engine, runtime.engine_mode) {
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
    }
}
