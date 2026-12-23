//! Closed typed OCI sandbox specification and its resolution step.
//!
//! [`SandboxSpec`] is a sealed struct — the only way to construct it
//! is [`resolve`], which converts [`crate::infra::config::SandboxConfig`] + [`RuntimeFacts`]
//! into a fully populated spec. All host-path, identity, mount, and
//! policy decisions are made here; the renderer (in `sandbox_renderer`)
//! only formats what the spec already contains.
//!
//! Pure module: no `tokio::process`, no `std::fs`, no global mutable
//! state. The only `std::env` access is the single parent-env capture
//! inside [`resolve`]; [`resolve_with_env`] takes an injected snapshot
//! instead. Every I/O-derived fact the resolver needs (worktree
//! owner uid/gid, host `.git` type, engine rootful/rootless mode) is
//! gathered by the pre-flight probe (`engine_probe`) and carried in
//! [`RuntimeFacts`].

mod environment;
mod facts;
mod helpers;
mod resolve;
mod types;
mod validate;

pub use self::environment::{
    BINARY_WORKER_ENV_KEYS, CANONICAL_ENV_KEYS, COMPAT_ENV_KEYS, CONDITIONAL_ENV_KEYS,
    HOST_LLM_API_KEY_ENV, WORKER_LLM_API_KEY_ENV,
};
pub use self::facts::RuntimeFacts;
pub use self::resolve::{resolve, resolve_with_env};
pub use self::types::{
    select_git_shadow, EngineMode, FixedSecurityPolicy, GitShadowKind, ImageRef, MountLabel,
    MountSpec, NetworkMode, ResolvedIdentity, ResourceLimits, SandboxEngine, SandboxSpec,
    TmpfsMount,
};
pub use self::validate::{is_engine_socket_path, validate_no_host_escalation};
