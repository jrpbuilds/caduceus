//! Daemon lab profiles resolved from the top-level `lab:` block.
//!
//! Invariants: commands exist only as literal argv arrays in daemon
//! YAML (no field can name a repo file or script path); per-phase
//! ceilings are required at load with no defaults, so a profile
//! cannot resolve until the operator supplies spend walls; fork
//! eligibility uses this block's own policy, never the review fork
//! policy. Config-only: resolution and predicates run nothing.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::setup::{is_valid_repo_slug, validate_digest_image_ref};
use super::{OciPullPolicy, SandboxNetwork};
use crate::github::fork_gate::ForkStatus;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LabConfig {
    pub fork_policy: LabForkPolicy,
    pub profiles: BTreeMap<String, LabProfile>,
}

impl LabConfig {
    pub fn profile_for(&self, repo: &str) -> Option<&LabProfile> {
        self.profiles.get(repo)
    }

    /// Same-repo PRs are lab-eligible on fork grounds alone; a fork
    /// needs its base slug in this block's own allow list. Missing
    /// head/base identity fails closed, like the review fork gate.
    pub fn fork_lab_allowed(&self, base_repo: &str, status: &ForkStatus) -> bool {
        match status {
            ForkStatus::SameRepo => true,
            ForkStatus::Fork { .. } => self.fork_policy.is_allowed(base_repo),
            ForkStatus::HeadRepoMissing | ForkStatus::BaseRepoMissing { .. } => false,
        }
    }

    pub fn lab_eligible(&self, base_repo: &str, status: &ForkStatus) -> bool {
        self.profile_for(base_repo).is_some() && self.fork_lab_allowed(base_repo, status)
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LabForkPolicy {
    pub allow_fork_prs: Vec<String>,
}

impl LabForkPolicy {
    pub fn is_allowed(&self, base_repo: &str) -> bool {
        self.allow_fork_prs.iter().any(|slug| slug == base_repo)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LabProfile {
    pub image: String,
    pub pull_policy: OciPullPolicy,
    pub setup_commands: Vec<Vec<String>>,
    pub test_command: Vec<String>,
    pub network: LabNetwork,
    pub ceilings: LabCeilings,
    pub resources: LabResources,
    pub effort: LabEffort,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LabNetwork {
    pub setup: SandboxNetwork,
    pub test: SandboxNetwork,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LabCeilings {
    pub setup_wall_seconds: u64,
    pub test_wall_seconds: u64,
    pub repro_wall_seconds: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LabResources {
    pub cpus: f64,
    pub memory_mb: u64,
    pub pids: u64,
    pub tmpfs_mb: u64,
    pub shm_mb: u64,
}

/// Wire names mirror the LLM reasoning-effort tokens so a later
/// dispatch mapping stays a rename, not a translation table.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LabEffort {
    None,
    Low,
    Medium,
    High,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RawLabConfig {
    pub fork_policy: Option<RawLabForkPolicy>,
    pub profiles: Option<BTreeMap<String, RawLabProfile>>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RawLabForkPolicy {
    pub allow_fork_prs: Option<Vec<String>>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RawLabProfile {
    pub image: Option<String>,
    pub pull_policy: Option<OciPullPolicy>,
    pub setup_commands: Option<Vec<Vec<String>>>,
    pub test_command: Option<Vec<String>>,
    pub network: Option<RawLabNetwork>,
    pub ceilings: Option<RawLabCeilings>,
    pub resources: Option<RawLabResources>,
    pub effort: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RawLabNetwork {
    pub setup: Option<SandboxNetwork>,
    pub test: Option<SandboxNetwork>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RawLabCeilings {
    pub setup_wall_seconds: Option<u64>,
    pub test_wall_seconds: Option<u64>,
    pub repro_wall_seconds: Option<u64>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RawLabResources {
    pub cpus: Option<f64>,
    pub memory_mb: Option<u64>,
    pub pids: Option<u64>,
    pub tmpfs_mb: Option<u64>,
    pub shm_mb: Option<u64>,
}

pub(crate) fn resolve_lab(
    raw: RawLabConfig,
    watched_repos: &[String],
    errors: &mut Vec<String>,
) -> LabConfig {
    let fork_policy =
        resolve_lab_fork_policy(raw.fork_policy.unwrap_or_default(), watched_repos, errors);
    let mut profiles = BTreeMap::new();
    for (slug, raw_profile) in raw.profiles.unwrap_or_default() {
        if !is_valid_repo_slug(&slug) {
            errors.push(format!(
                "lab.profiles lists malformed slug '{slug}' (expected owner/repo)"
            ));
        } else if !watched_repos.iter().any(|w| w == &slug) {
            errors.push(format!(
                "lab.profiles lists '{slug}' which is not in watched_repos"
            ));
        }
        let profile = resolve_lab_profile(&slug, raw_profile, errors);
        profiles.insert(slug, profile);
    }
    LabConfig {
        fork_policy,
        profiles,
    }
}

fn resolve_lab_fork_policy(
    raw: RawLabForkPolicy,
    watched_repos: &[String],
    errors: &mut Vec<String>,
) -> LabForkPolicy {
    let allow_fork_prs = raw.allow_fork_prs.unwrap_or_default();
    for slug in &allow_fork_prs {
        if !is_valid_repo_slug(slug) {
            errors.push(format!(
                "lab.fork_policy.allow_fork_prs lists malformed slug \
                 '{slug}' (expected owner/repo)"
            ));
        } else if !watched_repos.iter().any(|w| w == slug) {
            errors.push(format!(
                "lab.fork_policy.allow_fork_prs lists '{slug}' which \
                 is not in watched_repos"
            ));
        }
    }
    LabForkPolicy { allow_fork_prs }
}

fn resolve_lab_profile(slug: &str, raw: RawLabProfile, errors: &mut Vec<String>) -> LabProfile {
    let prefix = format!("lab.profiles.{slug}");
    let image = validate_digest_image_ref(&format!("{prefix}.image"), raw.image, errors);
    let pull_policy = raw.pull_policy.unwrap_or(OciPullPolicy::IfMissing);

    let test_field = format!("{prefix}.test_command");
    let test_command = match raw.test_command {
        Some(argv) if !argv.is_empty() => {
            validate_lab_argv(&argv, &test_field, errors);
            argv
        }
        _ => {
            errors.push(format!(
                "{test_field} is required and must be a non-empty argv array"
            ));
            Vec::new()
        }
    };
    let setup_commands = raw
        .setup_commands
        .unwrap_or_default()
        .into_iter()
        .enumerate()
        .map(|(index, argv)| {
            let field = format!("{prefix}.setup_commands[{index}]");
            if argv.is_empty() {
                errors.push(format!("{field} must not be empty"));
            } else {
                validate_lab_argv(&argv, &field, errors);
            }
            argv
        })
        .collect();

    let raw_network = raw.network.unwrap_or_default();
    if raw_network.test == Some(SandboxNetwork::Unrestricted) {
        errors.push(format!(
            "{prefix}.network.test must be 'none' (the lab test phase has no network egress)"
        ));
    }
    let network = LabNetwork {
        setup: raw_network.setup.unwrap_or_default(),
        test: raw_network.test.unwrap_or_default(),
    };

    let raw_ceilings = raw.ceilings.unwrap_or_default();
    let ceilings = LabCeilings {
        setup_wall_seconds: resolve_lab_ceiling(
            raw_ceilings.setup_wall_seconds,
            &format!("{prefix}.ceilings.setup_wall_seconds"),
            errors,
        ),
        test_wall_seconds: resolve_lab_ceiling(
            raw_ceilings.test_wall_seconds,
            &format!("{prefix}.ceilings.test_wall_seconds"),
            errors,
        ),
        repro_wall_seconds: resolve_lab_ceiling(
            raw_ceilings.repro_wall_seconds,
            &format!("{prefix}.ceilings.repro_wall_seconds"),
            errors,
        ),
    };

    let resources = resolve_lab_resources(raw.resources.unwrap_or_default(), &prefix, errors);
    let effort = resolve_lab_effort(raw.effort, &format!("{prefix}.effort"), errors);

    LabProfile {
        image,
        pull_policy,
        setup_commands,
        test_command,
        network,
        ceilings,
        resources,
        effort,
    }
}

fn resolve_lab_ceiling(value: Option<u64>, field: &str, errors: &mut Vec<String>) -> u64 {
    match value {
        Some(v) if v > 0 => v,
        _ => {
            errors.push(format!(
                "{field} is required and must be > 0 (lab ceilings have no defaults)"
            ));
            0
        }
    }
}

fn resolve_lab_effort(value: Option<String>, field: &str, errors: &mut Vec<String>) -> LabEffort {
    match value.as_deref() {
        None => {
            errors.push(format!(
                "{field} is required (expected 'none', 'low', 'medium', or 'high')"
            ));
            LabEffort::None
        }
        Some("none") => LabEffort::None,
        Some("low") => LabEffort::Low,
        Some("medium") => LabEffort::Medium,
        Some("high") => LabEffort::High,
        Some(other) => {
            errors.push(format!(
                "{field}: unknown value '{other}' \
                 (expected 'none', 'low', 'medium', or 'high')"
            ));
            LabEffort::None
        }
    }
}

fn resolve_lab_resources(
    raw: RawLabResources,
    prefix: &str,
    errors: &mut Vec<String>,
) -> LabResources {
    let cpus = raw.cpus.unwrap_or(2.0);
    if !cpus.is_finite() || cpus < 0.25 {
        errors.push(format!(
            "{prefix}.resources.cpus must be >= 0.25, got {cpus}"
        ));
    }
    let memory_mb = raw.memory_mb.unwrap_or(2048);
    if memory_mb < 64 {
        errors.push(format!(
            "{prefix}.resources.memory_mb must be >= 64, got {memory_mb}"
        ));
    }
    let pids = raw.pids.unwrap_or(256);
    if pids < 16 {
        errors.push(format!("{prefix}.resources.pids must be >= 16, got {pids}"));
    }
    // Zero tmpfs/shm means the engine's unbounded default size, so
    // the floor refuses it rather than weakening the bounded baseline.
    let tmpfs_mb = raw.tmpfs_mb.unwrap_or(256);
    if tmpfs_mb < 1 {
        errors.push(format!(
            "{prefix}.resources.tmpfs_mb must be >= 1, got {tmpfs_mb}"
        ));
    }
    let shm_mb = raw.shm_mb.unwrap_or(64);
    if shm_mb < 1 {
        errors.push(format!(
            "{prefix}.resources.shm_mb must be >= 1, got {shm_mb}"
        ));
    }
    LabResources {
        cpus,
        memory_mb,
        pids,
        tmpfs_mb,
        shm_mb,
    }
}

// Scope note: the repo-relative guard covers argv[0] program paths
// only (F13). Slashed program names are intended (`vendor/bin/phpunit`
// is the canonical test command), and later elements are
// operator-authored literal arguments the daemon config already
// fully specifies; how they resolve in-container is L3 dispatch
// behaviour, not a load-time sourcing question. Refusing every
// path-shaped element would reject legitimate operator commands.
fn validate_lab_argv(argv: &[String], field: &str, errors: &mut Vec<String>) {
    for (index, arg) in argv.iter().enumerate() {
        if arg.is_empty() {
            errors.push(format!("{field}[{index}] must not be empty"));
        }
    }
    if let Some(argv0) = argv.first() {
        let repo_relative =
            argv0 == "." || argv0 == ".." || argv0.starts_with("./") || argv0.starts_with("../");
        if repo_relative {
            errors.push(format!(
                "{field}[0] must not be a repo-relative path \
                 ('./' or '../' prefix), got: {argv0:?}"
            ));
        }
    }
}
