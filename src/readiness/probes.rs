use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::executor::oci_image::ImageAcquisition;
use crate::executor::sandbox_spec::SandboxEngine;
use crate::github::GitHubAppProvider;
use crate::infra::config::{
    resolve_auth_plan, AuthResolution, Config, GhRunner, OsEnv, RealGhRunner, TokenEnv,
};
use crate::infra::error::{CaduceusError, CaduceusResult, ReadinessFailure};
use crate::review::RepositoryId;

use super::checks::{
    check_filesystem, check_image, check_network, check_primitives, check_resources, find_string,
};
use super::types::{
    assemble_report, processor_log_status, sqlite_store_report, usd_pricing_report, CheckId,
    CheckResult, DiagnosticStatus, GithubAppDiagnostic, ReadinessReport, ReadinessVerdict,
};

const CHECK_TIMEOUT: Duration = Duration::from_secs(15);

/// Test and production seams for host-derived paths.
#[derive(Clone, Debug)]
pub struct ProbeOptions {
    pub cgroup_root: PathBuf,
    /// Override the engine executable for deterministic tests.
    pub engine_binary: Option<PathBuf>,
}

impl Default for ProbeOptions {
    fn default() -> Self {
        Self {
            cgroup_root: PathBuf::from("/sys/fs/cgroup"),
            engine_binary: None,
        }
    }
}

/// Execute the mandatory checks live.  A TrustedHost configuration
/// with reduced containment acknowledged passes the engine check
/// without a sandbox section; any other sandbox-less configuration
/// still returns an actionable failure rather than a panic.
pub async fn run_live(cfg: &Config) -> ReadinessReport {
    let mut report = run_live_with_options(cfg, &ProbeOptions::default()).await;
    // Doctor-only: the dispatch path (`assert_live` →
    // `run_live_with_options`) must not pay a token exchange per
    // launch, so the GitHub App probe attaches here.
    report.diagnostic_github_app = probe_github_app(cfg, &OsEnv, &RealGhRunner).await;
    report
}

pub async fn run_live_with_options(cfg: &Config, options: &ProbeOptions) -> ReadinessReport {
    run_live_inner(cfg, options, true).await
}

/// Shared live-probe body. The diagnostic snapshots (SQLite
/// store `quick_check` scan, per-class disk walk, processor-log
/// tail scan) are doctor presentation only; the dispatch-time
/// `assert_live` path passes `false` so OCI dispatch never pays
/// for informational report fields.
async fn run_live_inner(
    cfg: &Config,
    options: &ProbeOptions,
    include_diagnostics: bool,
) -> ReadinessReport {
    let Some(sandbox) = cfg.sandbox.as_ref() else {
        // TrustedHost installs legitimately carry no sandbox section
        // (the loader enforces the acknowledgement), so their engine
        // check is the mode acknowledgement plus the
        // engine-independent filesystem sanity check.
        let checks = if matches!(
            cfg.executor_mode,
            crate::executor::ExecutorKind::TrustedHost
        ) && cfg.reduced_containment_acknowledged
        {
            vec![
                CheckResult::pass(
                    CheckId::Engine,
                    "trusted_host mode with reduced containment acknowledged",
                ),
                check_filesystem(cfg),
            ]
        } else {
            vec![CheckResult::fail(
                CheckId::Engine,
                "no sandbox configuration is present",
                "configure executor_mode: oci and a complete sandbox section, or keep trusted_host mode",
            )]
        };
        let mut report = assemble_report(checks);
        if include_diagnostics {
            report.sqlite_store = sqlite_store_report(cfg);
            report.disk_classes = crate::state::retention::disk_class_usage(&cfg.state_dir);
            report.processor_log = processor_log_status(cfg);
            report.usd_pricing = usd_pricing_report(cfg);
            report.resolved_engine =
                Some(crate::executor::oci_tail::resolved_engine_kind(cfg).to_string());
        }
        return report;
    };

    let mut checks = Vec::with_capacity(CheckId::ALL.len());
    let engine_path = options
        .engine_binary
        .clone()
        .map(Ok)
        .unwrap_or_else(|| which::which(sandbox.engine.binary_name()));
    checks.push(match engine_path {
        Ok(ref path) => CheckResult::pass(
            CheckId::Platform,
            if cfg!(target_os = "linux") {
                format!(
                    "Linux host; {} resolves to {}",
                    sandbox.engine.binary_name(),
                    path.display()
                )
            } else {
                format!(
                    "unsupported host platform {}; {} resolves to {}",
                    std::env::consts::OS,
                    sandbox.engine.binary_name(),
                    path.display()
                )
            },
        ),
        Err(_) => CheckResult::fail(
            CheckId::Platform,
            format!("{} is not executable on PATH", sandbox.engine.binary_name()),
            format!(
                "install {} and make it available on PATH",
                sandbox.engine.binary_name()
            ),
        ),
    });
    if !cfg!(target_os = "linux") {
        checks[0] = CheckResult::fail(
            CheckId::Platform,
            format!("unsupported host platform {}", std::env::consts::OS),
            "run OCI workers on a supported Linux host",
        );
    }

    let engine_binary = engine_path.as_ref().ok().cloned();
    let info = EngineInfo::query(sandbox.engine, engine_binary.as_deref()).await;
    match &info {
        Ok(info) => {
            checks.push(CheckResult::pass(
                CheckId::Engine,
                format!(
                    "{} daemon is reachable{}",
                    sandbox.engine.binary_name(),
                    info.version_detail()
                ),
            ));
            match info.mode(sandbox.engine) {
                Ok((mode, userns_remap)) => {
                    checks.push(CheckResult::pass(
                        CheckId::Mode,
                        format!("{} mode detected", mode_name(mode)),
                    ));
                    checks.push(if userns_remap {
                        CheckResult::fail(
                            CheckId::Namespace,
                            "rootful engine reports userns-remap",
                            "disable userns-remap or switch the engine to a supported rootless configuration",
                        )
                    } else {
                        CheckResult::pass(CheckId::Namespace, "engine namespace mapping is supported")
                    });
                }
                Err(detail) => {
                    checks.push(CheckResult::fail(
                        CheckId::Mode,
                        detail.clone(),
                        "run the configured engine's info command and repair the daemon configuration",
                    ));
                    checks.push(CheckResult::fail(
                        CheckId::Namespace,
                        "namespace safety could not be evaluated",
                        "make the engine info probe succeed before dispatching OCI workers",
                    ));
                }
            }
            checks.push(check_resources(options, info));
            checks.push(check_primitives(info));
        }
        Err(detail) => {
            checks.push(CheckResult::fail(
                CheckId::Engine,
                detail.clone(),
                format!(
                    "start the {} daemon and confirm `{}` succeeds",
                    sandbox.engine.binary_name(),
                    sandbox.engine.binary_name()
                ),
            ));
            for id in [
                CheckId::Mode,
                CheckId::Namespace,
                CheckId::Resources,
                CheckId::Primitives,
            ] {
                checks.push(CheckResult::fail(
                    id,
                    "engine-dependent check could not run",
                    "repair engine reachability and rerun `caduceus doctor`",
                ));
            }
        }
    }

    checks.push(check_filesystem(cfg));
    checks.push(check_network(sandbox.engine, sandbox.network, engine_binary.as_deref()).await);
    let (image_check, verified_image) = check_image(
        sandbox.engine,
        &sandbox.image,
        sandbox.pull_policy,
        engine_binary.as_deref(),
    )
    .await;
    checks.push(image_check);
    checks.sort_by_key(|check| check.id);
    let mut report = assemble_report(checks);
    report.verified_image = verified_image;
    if include_diagnostics {
        report.sqlite_store = sqlite_store_report(cfg);
        report.disk_classes = crate::state::retention::disk_class_usage(&cfg.state_dir);
        report.processor_log = processor_log_status(cfg);
        report.usd_pricing = usd_pricing_report(cfg);
        report.resolved_engine =
            Some(crate::executor::oci_tail::resolved_engine_kind(cfg).to_string());
    }
    report
}

/// Probe GitHub App auth health for `doctor`: resolve the auth
/// plan, build the provider, and mint an installation token
/// (pinned installation, or the installation resolved for the
/// first parseable `watched_repos` entry). Returns `None` when
/// no `github_app` block is configured. Detail strings name
/// only sources and outcomes — never key or token material.
pub async fn probe_github_app(
    cfg: &Config,
    env: &dyn TokenEnv,
    runner: &dyn GhRunner,
) -> Option<GithubAppDiagnostic> {
    cfg.github_app.as_ref()?;
    let diagnostic = match resolve_auth_plan(cfg, env, runner) {
        Err(err) => GithubAppDiagnostic {
            status: DiagnosticStatus::Failure,
            detail: format!("github_app credentials could not be loaded: {err}"),
        },
        Ok(AuthResolution::Static(_)) => GithubAppDiagnostic {
            status: DiagnosticStatus::Skip,
            detail: "github_app block present but the static token chain resolved".to_string(),
        },
        Ok(AuthResolution::App {
            config,
            private_key_pem,
        }) => match GitHubAppProvider::new(&config, &private_key_pem, &cfg.api_base) {
            Err(err) => GithubAppDiagnostic {
                status: DiagnosticStatus::Failure,
                detail: format!("github_app private key rejected: {err}"),
            },
            Ok(provider) => {
                let (target, description) = match github_app_probe_target(cfg, &config) {
                    Ok(pair) => pair,
                    Err(diagnostic) => return Some(diagnostic),
                };
                let probed =
                    tokio::time::timeout(CHECK_TIMEOUT, provider.token_for_repo(&target)).await;
                match probed {
                    Ok(Some(_)) => GithubAppDiagnostic {
                        status: DiagnosticStatus::Pass,
                        detail: format!(
                            "github app installation token minted ({description})"
                        ),
                    },
                    Ok(None) => GithubAppDiagnostic {
                        status: DiagnosticStatus::Failure,
                        detail: format!(
                            "github app installation token exchange failed ({description}); see daemon logs for detail"
                        ),
                    },
                    Err(_) => GithubAppDiagnostic {
                        status: DiagnosticStatus::Failure,
                        detail: format!(
                            "github app probe timed out after {}s ({description})",
                            CHECK_TIMEOUT.as_secs()
                        ),
                    },
                }
            }
        },
    };
    Some(diagnostic)
}

/// Choose the repo identity the doctor probe mints a token for:
/// the pinned installation (empty identity) or the first
/// `watched_repos` entry that parses to an owner/repo pair.
fn github_app_probe_target(
    cfg: &Config,
    config: &crate::infra::config::GitHubAppConfig,
) -> Result<(RepositoryId, String), GithubAppDiagnostic> {
    if let Some(installation_id) = config.installation_id {
        return Ok((
            RepositoryId {
                owner: String::new(),
                repo: String::new(),
            },
            format!("pinned installation {installation_id}"),
        ));
    }
    for entry in &cfg.watched_repos {
        if let Some(repository_id) = parse_watched_repo(entry) {
            return Ok((
                RepositoryId {
                    owner: repository_id.0.clone(),
                    repo: repository_id.1.clone(),
                },
                format!("installation for {}/{}", repository_id.0, repository_id.1),
            ));
        }
    }
    Err(GithubAppDiagnostic {
        status: DiagnosticStatus::Skip,
        detail:
            "no installation pin configured and no watched_repos entry parses to owner/repo; cannot resolve an installation to probe"
                .to_string(),
    })
}

/// Parse a `watched_repos` entry (`owner/repo` or a github.com
/// URL) into its owner/repo pair for probe targeting.
fn parse_watched_repo(entry: &str) -> Option<(String, String)> {
    let trimmed = entry.trim().trim_end_matches('/');
    let path = match trimmed.split_once("://") {
        Some((_scheme, rest)) => rest.split_once('/')?.1,
        None => trimmed,
    };
    let path = path.strip_suffix(".git").unwrap_or(path);
    let mut segments = path.split('/').filter(|s| !s.is_empty());
    let owner = segments.next()?;
    let repo = segments.next()?;
    if owner.contains(char::is_whitespace) || repo.contains(char::is_whitespace) {
        return None;
    }
    Some((owner.to_string(), repo.to_string()))
}

/// Refuse an OCI dispatch using only current live observations.
pub async fn assert_live(cfg: &Config) -> CaduceusResult<ImageAcquisition> {
    assert_live_with_options(cfg, &ProbeOptions::default()).await
}

/// Refuse an OCI dispatch using current observations and an optional test
/// seam. The report cache is intentionally not part of this function.
pub async fn assert_live_with_options(
    cfg: &Config,
    options: &ProbeOptions,
) -> CaduceusResult<ImageAcquisition> {
    let report = run_live_inner(cfg, options, false).await;
    if report.verdict == ReadinessVerdict::Ready {
        return report.verified_image.ok_or_else(|| {
            CaduceusError::Other("readiness passed without verified image facts".to_string())
        });
    }
    let failures = report
        .mandatory_failures()
        .map(|check| ReadinessFailure {
            check: check.id.to_string(),
            detail: check.detail.clone(),
            remediation: check
                .remediation
                .clone()
                .unwrap_or_else(|| "repair the failing host or configuration check".to_string()),
        })
        .collect::<Vec<_>>();
    Err(CaduceusError::OciReadinessUnavailable {
        failed_checks: failures,
    })
}

fn mode_name(mode: crate::executor::sandbox_spec::EngineMode) -> &'static str {
    match mode {
        crate::executor::sandbox_spec::EngineMode::Rootful => "rootful",
        crate::executor::sandbox_spec::EngineMode::Rootless => "rootless",
    }
}

#[derive(Clone, Debug)]
pub(super) struct EngineInfo {
    pub(super) mode_output: String,
    pub(super) json: serde_json::Value,
}

impl EngineInfo {
    async fn query(engine: SandboxEngine, binary: Option<&Path>) -> Result<Self, String> {
        let mode_format = match engine {
            SandboxEngine::Docker => "{{.SecurityOptions}}",
            SandboxEngine::Podman => "{{.Host.Security.Rootless}}",
        };
        let json_format = match engine {
            SandboxEngine::Docker => "{{json .}}",
            SandboxEngine::Podman => "json",
        };
        let mode = run_engine(engine, binary, ["info", "--format", mode_format]).await?;
        let json = run_engine(engine, binary, ["info", "--format", json_format]).await?;
        let parsed = serde_json::from_str(&json)
            .map_err(|err| format!("engine info JSON is invalid: {err}"))?;
        Ok(Self {
            mode_output: mode,
            json: parsed,
        })
    }

    fn mode(
        &self,
        engine: SandboxEngine,
    ) -> Result<(crate::executor::sandbox_spec::EngineMode, bool), String> {
        crate::executor::engine_probe::parse_engine_mode(engine, &self.mode_output)
            .map_err(|err| err.to_string())
    }

    fn version_detail(&self) -> String {
        find_string(&self.json, &["ServerVersion", "Version"])
            .map(|version| format!(" (server {version})"))
            .unwrap_or_default()
    }
}

pub(super) async fn run_engine<I, S>(
    engine: SandboxEngine,
    binary: Option<&Path>,
    args: I,
) -> Result<String, String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<std::ffi::OsStr>,
{
    let output = tokio::time::timeout(
        CHECK_TIMEOUT,
        tokio::process::Command::new(binary.unwrap_or_else(|| Path::new(engine.binary_name())))
            .args(args)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .output(),
    )
    .await
    .map_err(|_| "engine command timed out".to_string())?
    .map_err(|err| format!("engine command could not start: {err}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(if stderr.is_empty() {
            format!("engine command exited with {}", output.status)
        } else {
            stderr
        });
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}
