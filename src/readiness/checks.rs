use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, PermissionsExt};

use crate::executor::oci_engine::OciImageAdapter;
use crate::executor::oci_image::{self, ImageAcquisition};
use crate::executor::oci_platform::HostPlatform;
use crate::executor::sandbox_spec::SandboxEngine;
use crate::infra::config::{Config, OciPullPolicy, SandboxNetwork};
use crate::infra::disk;
use crate::infra::error::CaduceusError;

use super::probes::{run_engine, EngineInfo, ProbeOptions};
use super::types::{CheckId, CheckResult};

pub(super) fn check_resources(options: &ProbeOptions, info: &EngineInfo) -> CheckResult {
    let version = find_string(&info.json, &["CgroupVersion", "cgroupVersion"]);
    let required = ["cpu", "memory", "pids"];
    let controllers_path = options.cgroup_root.join("cgroup.controllers");
    if let Some(version) = version {
        if matches!(version.as_str(), "2" | "v2") {
            match std::fs::read_to_string(&controllers_path) {
                Ok(contents) => {
                    let found: BTreeSet<&str> = contents.split_whitespace().collect();
                    let missing: Vec<&str> = required
                        .iter()
                        .copied()
                        .filter(|name| !found.contains(name))
                        .collect();
                    if missing.is_empty() {
                        return CheckResult::pass(
                            CheckId::Resources,
                            "cgroup v2 exposes cpu, memory, and pids",
                        );
                    }
                    return CheckResult::fail(
                        CheckId::Resources,
                        format!(
                            "cgroup v2 is missing controller(s): {}",
                            missing.to_vec().join(", ")
                        ),
                        "delegate cpu, memory, and pids controllers to the engine's cgroup scope",
                    );
                }
                Err(err) => {
                    return CheckResult::fail(
                        CheckId::Resources,
                        format!("cannot read {}: {err}", controllers_path.display()),
                        "make the engine cgroup scope readable and delegate cpu, memory, and pids",
                    )
                }
            }
        }
    }
    let missing: Vec<&str> = required
        .iter()
        .copied()
        .filter(|name| !options.cgroup_root.join(name).exists())
        .collect();
    if missing.is_empty() {
        CheckResult::pass(CheckId::Resources, "cgroup controller paths are available")
    } else {
        CheckResult::fail(
            CheckId::Resources,
            format!(
                "required cgroup controller(s) are unavailable: {}",
                missing.to_vec().join(", ")
            ),
            "mount and delegate cpu, memory, and pids cgroup controllers to the engine",
        )
    }
}

pub(super) fn check_primitives(info: &EngineInfo) -> CheckResult {
    let driver = find_string(
        &info.json,
        &[
            "CgroupDriver",
            "CgroupManager",
            "cgroupDriver",
            "cgroupManager",
            "Driver",
        ],
    );
    match driver {
        Some(driver) if !driver.eq_ignore_ascii_case("none") => CheckResult::pass(
            CheckId::Primitives,
            format!("engine reports cgroup driver {driver}"),
        ),
        Some(_) => CheckResult::fail(
            CheckId::Primitives,
            "engine reports no usable cgroup driver",
            "configure the engine with cgroup resource-control support",
        ),
        None => CheckResult::fail(
            CheckId::Primitives,
            "engine did not report a cgroup driver",
            "upgrade or configure the engine so its resource driver is exposed",
        ),
    }
}

pub(super) fn check_filesystem(cfg: &Config) -> CheckResult {
    let paths = [
        ("state", cfg.state_dir.clone(), false),
        ("repository-storage", cfg.repo_storage_root.clone(), true),
        ("worktree", cfg.workdir_base.clone(), false),
    ];
    let watchdog_paths: Vec<PathBuf> = paths.iter().map(|(_, path, _)| path.clone()).collect();
    for (role, path, strict_mode) in &paths {
        let metadata = match std::fs::symlink_metadata(path) {
            Ok(metadata) => metadata,
            Err(err) => {
                return CheckResult::fail(
                    CheckId::Filesystem,
                    format!("required {role} directory is missing: {} ({err})", path.display()),
                    "create the state, repository-storage, and worktree directories with daemon ownership",
                )
            }
        };
        if metadata.file_type().is_symlink() {
            return CheckResult::fail(
                CheckId::Filesystem,
                format!("required directory is a symlink: {}", path.display()),
                "replace the symlink with a daemon-owned directory",
            );
        }
        if !metadata.is_dir() {
            return CheckResult::fail(
                CheckId::Filesystem,
                format!("required path is not a directory: {}", path.display()),
                "replace the configured path with a daemon-owned directory",
            );
        }
        #[cfg(unix)]
        {
            let mode = metadata.permissions().mode() & 0o777;
            let mode_ok = if *strict_mode {
                mode == 0o700
            } else {
                mode & 0o022 == 0
            };
            if !mode_ok {
                return CheckResult::fail(
                    CheckId::Filesystem,
                    if *strict_mode {
                        format!("{} has mode {mode:03o}; expected 700", path.display())
                    } else {
                        format!(
                            "{} has mode {mode:03o}; group/other write access is not allowed",
                            path.display()
                        )
                    },
                    if *strict_mode {
                        format!("chmod 700 {}", path.display())
                    } else {
                        format!("chmod u+rwX,go-w {}", path.display())
                    },
                );
            }
            let owner = nix::unistd::Uid::effective().as_raw();
            if metadata.uid() != owner {
                return CheckResult::fail(
                    CheckId::Filesystem,
                    format!(
                        "{} is owned by uid {}, expected daemon uid {}",
                        path.display(),
                        metadata.uid(),
                        owner
                    ),
                    format!("chown {} {}", owner, path.display()),
                );
            }
        }
    }
    let samples = match disk::sample_free_bytes(&watchdog_paths) {
        Ok(samples) => samples,
        Err(err) => {
            return CheckResult::fail(
                CheckId::Filesystem,
                format!("filesystem probe failed: {err}"),
                "make all configured storage paths readable and writable, then rerun doctor",
            )
        }
    };
    let reserve = cfg
        .sandbox()
        .reserved_host_disk_mb
        .saturating_mul(1024 * 1024);
    if let Some(sample) = samples.iter().find(|sample| sample.free_bytes < reserve) {
        return CheckResult::fail(
            CheckId::Filesystem,
            format!(
                "{} has {} bytes free below the {} byte reserve",
                sample.representative_path.display(),
                sample.free_bytes,
                reserve
            ),
            "free space on every filesystem hosting Caduceus state and worktrees",
        );
    }
    CheckResult::pass(
        CheckId::Filesystem,
        "configured storage paths and disk reserve are healthy",
    )
}

pub(super) async fn check_network(
    engine: SandboxEngine,
    network: SandboxNetwork,
    binary: Option<&Path>,
) -> CheckResult {
    if network == SandboxNetwork::None {
        return CheckResult::pass(
            CheckId::Network,
            "network none is representable by the configured engine",
        );
    }
    match run_engine(engine, binary, ["network", "inspect", "bridge"]).await {
        Ok(_) => CheckResult::pass(CheckId::Network, "the default bridge network is available"),
        Err(detail) => CheckResult::fail(
            CheckId::Network,
            format!("default bridge network is unavailable: {detail}"),
            "create or repair the engine's default bridge network, or select network: none",
        ),
    }
}

pub(super) async fn check_image(
    engine: SandboxEngine,
    image_ref: &str,
    policy: OciPullPolicy,
    binary: Option<&Path>,
) -> (CheckResult, Option<ImageAcquisition>) {
    if !is_digest_pinned(image_ref) {
        return (
            CheckResult::fail(
                CheckId::Image,
                "configured image is not digest-pinned",
                "set sandbox.image to name@sha256:<64 hex characters>",
            ),
            None,
        );
    }
    let adapter = binary
        .map(|path| OciImageAdapter::with_binary(engine, path))
        .unwrap_or_else(|| OciImageAdapter::new(engine));
    let host = crate::executor::oci_platform::host_platform();
    let acquisition =
        match oci_image::acquire_image_with_adapter(&adapter, image_ref, policy, &host).await {
            Ok(acquisition) => acquisition,
            Err(err) => return (image_failure(err), None),
        };
    (
        CheckResult::pass(
            CheckId::Image,
            format!(
                "{} is present, digest-verified, and matches {}",
                image_ref,
                platform_name(&host)
            ),
        ),
        Some(acquisition),
    )
}

fn image_failure(err: CaduceusError) -> CheckResult {
    CheckResult::fail(
        CheckId::Image,
        err.to_string(),
        "make the configured immutable image present or pullable for this host architecture",
    )
}

fn platform_name(platform: &HostPlatform) -> String {
    platform
        .variant
        .as_deref()
        .map(|variant| format!("{}/{}", platform.architecture, variant))
        .unwrap_or_else(|| platform.architecture.clone())
}

fn is_digest_pinned(reference: &str) -> bool {
    let Some((name, digest)) = reference.rsplit_once("@sha256:") else {
        return false;
    };
    !name.is_empty() && digest.len() == 64 && digest.bytes().all(|byte| byte.is_ascii_hexdigit())
}

pub(super) fn find_string(value: &serde_json::Value, keys: &[&str]) -> Option<String> {
    match value {
        serde_json::Value::Object(map) => {
            for key in keys {
                if let Some(value) = map.get(*key).and_then(serde_json::Value::as_str) {
                    return Some(value.to_string());
                }
            }
            map.values().find_map(|value| find_string(value, keys))
        }
        serde_json::Value::Array(values) => {
            values.iter().find_map(|value| find_string(value, keys))
        }
        _ => None,
    }
}
