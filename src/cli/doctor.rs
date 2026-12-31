//! `caduceus doctor` handlers: `--config-check` advisories, `--llm-probe`,
//! the readiness report, and the optional OCI diagnostic canary.

use caduceus::config::{Config, ReviewEngine};
use caduceus::error::{CaduceusError, CaduceusResult};
use caduceus::executor::oci::OciExecutor;
use caduceus::executor::{Executor, ExecutorSpec, IssueWorkTarget, WorkTarget};
use caduceus::issue::IssueKey;
use caduceus::llm::probe::run_probe;
use caduceus::llm::ThinkingClass;
use caduceus::readiness::{self, DiagnosticCanary, DiagnosticStatus, ReadinessVerdict};
use caduceus::ui::layout::wrap_hanging_ansi;
use caduceus::ui::measure::visible_width;
use caduceus::ui::sanitize::neutralize_controls;
use caduceus::ui::{Glyphs, LayoutMode, TermCaps, Theme};

use super::ThinkingArg;

/// `doctor --config-check`: validate the flat 3.0 YAML config schema
/// using the same `Config::from_raw` validation as daemon load, and
/// emit LLM configuration advisories without requiring live GitHub
/// tokens, state dirs, readiness checks, or canary runs.
/// Resolution/read/parse/validation errors propagate as `CaduceusError`
/// (exit 1 via `main`).
pub(super) fn run_config_check(
    json: bool,
    config: Option<std::path::PathBuf>,
    caps: TermCaps,
) -> CaduceusResult<()> {
    let env = caduceus::config::RawEnv::from_process_env();
    let (path, raw) = match config {
        Some(p) => {
            let expanded = caduceus::config::expand_leading_tilde(p);
            let raw = caduceus::config::load::load_raw_from(&expanded)?;
            (expanded, raw)
        }
        None => caduceus::config::load::load_raw_from_env(&env)?,
    };
    let mut cfg = Config::from_raw(raw, &caduceus::config::LoadContext { env: env.clone() })?;
    if let Some(ref value) = env.caduceus_dry_run {
        cfg.apply_dry_run_env(value)?;
    }

    let mut warnings: Vec<String> = Vec::new();
    let model_configured = std::env::var("CADUCEUS_LLM_MODEL")
        .map(|v| !v.trim().is_empty())
        .unwrap_or(false);
    if !model_configured {
        warnings.push(
            "CADUCEUS_LLM_MODEL is not set (required by the 3.0 in-process engine; the OCI path does not need it)"
                .to_string(),
        );
    }
    let engine_in_process = matches!(
        cfg.review.as_ref().map(|review| review.engine),
        Some(ReviewEngine::InProcess)
    );
    if engine_in_process && !model_configured {
        warnings.push(
            "review.engine is in_process but CADUCEUS_LLM_MODEL is not set: in-process reviews will fail terminally until it is configured"
                .to_string(),
        );
    }

    // Cleartext-HTTP advisory: http base URL with an API key configured
    // travels unencrypted. Key presence is boolean; value is never logged.
    if let Some(advisory) = cleartext_http_advisory() {
        warnings.push(advisory);
    }

    // Egress naming: under the in-process engine the daemon sends review
    // content to `CADUCEUS_LLM_BASE_URL` directly.
    if engine_in_process {
        if let Some(advisory) = base_url_egress_advisory() {
            warnings.push(advisory);
        }
    }

    // Verifier-model advisory: warn when resolved verifier equals
    // resolved finder under `in_process`.
    if engine_in_process {
        if let Some(advisory) = verifier_model_advisory() {
            warnings.push(advisory);
        }
    }

    if json {
        let doc = serde_json::json!({
            "config": path.display().to_string(),
            "findings": serde_json::Value::Array(Vec::new()),
            "warnings": warnings,
        });
        println!("{}", serde_json::to_string_pretty(&doc)?);
    } else if caps.stdout.layout == LayoutMode::Rich {
        let out_caps = caps.stdout;
        let theme = Theme::for_stream(out_caps);
        let glyphs = Glyphs::for_stream(out_caps);
        let safe_path = neutralize_controls(&path.display().to_string());
        println!(
            "{}  {}",
            theme.paint(theme.ok_bold, &format!("{} config valid", glyphs.ok)),
            theme.paint(theme.neutral, &safe_path)
        );
        for warning in &warnings {
            let line = format!(
                "  {} {}",
                theme.paint(theme.warn_bold, &format!("{} warning", glyphs.warn)),
                neutralize_controls(warning)
            );
            if visible_width(&line) <= out_caps.width {
                println!("{line}");
            } else {
                println!("{}", wrap_hanging_ansi(&line, out_caps.width, 4));
            }
        }
    } else {
        println!(
            "config: valid ({})",
            neutralize_controls(&path.display().to_string())
        );
        for warning in &warnings {
            println!("warning: {}", neutralize_controls(warning));
        }
    }
    Ok(())
}

/// Cleartext-HTTP advisory for `doctor --config-check`: fires
/// exactly when `CADUCEUS_LLM_BASE_URL` parses with scheme
/// `http` and `CADUCEUS_LLM_API_KEY` is present and non-blank.
/// Wording classifies the host (loopback informational,
/// private/LAN warning, public will-be-refused); the rendered
/// origin is scheme+host+port from the parsed URL only.
fn cleartext_http_advisory() -> Option<String> {
    let raw = std::env::var("CADUCEUS_LLM_BASE_URL").ok()?;
    let url = url::Url::parse(raw.trim()).ok()?;
    if url.scheme() != "http" {
        return None;
    }
    let key_present = std::env::var("CADUCEUS_LLM_API_KEY")
        .map(|value| !value.trim().is_empty())
        .unwrap_or(false);
    if !key_present {
        return None;
    }
    let shown = caduceus::llm::capabilities::display_origin(url.as_str());
    Some(match caduceus::llm::client::classify_http_host(&url) {
        caduceus::llm::client::HttpHostClass::Loopback => {
            "CADUCEUS_LLM_BASE_URL is http:// loopback with an API key configured; \
                 the key stays on this host"
                .to_string()
        }
        caduceus::llm::client::HttpHostClass::PrivateOrLan => format!(
            "CADUCEUS_LLM_BASE_URL is cleartext http:// ({shown}) with an API key \
                 configured; the key and review content traverse the LAN unencrypted"
        ),
        caduceus::llm::client::HttpHostClass::Public => format!(
            "CADUCEUS_LLM_BASE_URL is cleartext http:// ({shown}) with an API key \
                 configured; the in-process engine will refuse this base URL \
                 (https required for public hosts)"
        ),
    })
}

/// Egress naming for `doctor --config-check`:
/// fires when `CADUCEUS_LLM_BASE_URL` is set and parses, so
/// the in-process gateway destination is always explicit.
/// Http origins are named by [`cleartext_http_advisory`]
/// only when an API key is configured, so the http skip
/// mirrors that gate: a keyless http gateway is named here
/// instead of nowhere. Origin only (scheme+host+port); no
/// key material is ever read.
fn base_url_egress_advisory() -> Option<String> {
    let raw = std::env::var("CADUCEUS_LLM_BASE_URL").ok()?;
    if raw.trim().is_empty() {
        return None;
    }
    let url = url::Url::parse(raw.trim()).ok()?;
    if url.scheme() == "http" {
        let key_present = std::env::var("CADUCEUS_LLM_API_KEY")
            .map(|value| !value.trim().is_empty())
            .unwrap_or(false);
        if key_present {
            return None;
        }
    }
    let shown = caduceus::llm::capabilities::display_origin(url.as_str());
    Some(format!(
        "CADUCEUS_LLM_BASE_URL is set ({shown}); in-process reviews send \
         content to this gateway directly from the daemon"
    ))
}

/// Verifier-model advisory for `doctor --config-check`:
/// fires when the resolved verifier model equals
/// the resolved finder model — set explicitly equal, or reached
/// via the verifier→model fallback (`CADUCEUS_LLM_MODEL_VERIFIER` unset
/// falls back to `CADUCEUS_LLM_MODEL`). Comparison uses the same
/// trim-and-drop-empty normalisation as `LlmConfig::from_raw_env`.
/// No model-strength ordering exists in the codebase, so this
/// covers equality only — a "weaker" verifier cannot be judged.
/// The caller gates this to the `in_process` engine (the only path
/// where these env vars resolve a verifier). Advisory only:
/// resolution and exit semantics unchanged.
fn verifier_model_advisory() -> Option<String> {
    let finder = std::env::var("CADUCEUS_LLM_MODEL")
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())?;
    let verifier = std::env::var("CADUCEUS_LLM_MODEL_VERIFIER")
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty());
    Some(match verifier {
        Some(verifier) if verifier == finder => format!(
            "CADUCEUS_LLM_MODEL_VERIFIER equals CADUCEUS_LLM_MODEL ({finder}); \
             the verifier resolves to the same model as the finder, so verification \
             is not independent — set CADUCEUS_LLM_MODEL_VERIFIER to a distinct model"
        ),
        Some(_) => return None,
        None => format!(
            "CADUCEUS_LLM_MODEL_VERIFIER is not set; the verifier falls back to \
             CADUCEUS_LLM_MODEL ({finder}), so verification runs on the finder \
             model — set CADUCEUS_LLM_MODEL_VERIFIER to a distinct model for an \
             independent verification pass"
        ),
    })
}

/// `doctor --llm-probe` dispatch: bypasses readiness entirely
/// (no readiness verdict, no informational report, no canary) —
/// its exit classes are the probe matrix's own (0/1/2).
pub(super) fn run_llm_probe(
    json: bool,
    record_thinking: Option<ThinkingArg>,
    caps: TermCaps,
) -> CaduceusResult<()> {
    let config = Config::load_for_cli()?;
    let engine_in_process = matches!(
        config.review.as_ref().map(|section| section.engine),
        Some(ReviewEngine::InProcess)
    );
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|err| CaduceusError::Other(format!("build probe runtime: {err}")))?;
    let outcome = runtime.block_on(run_probe(
        &config.llm,
        engine_in_process,
        &config.state_dir,
        record_thinking.map(ThinkingClass::from),
        caduceus::llm::client::DEFAULT_BASE_DELAY,
    ));
    for warning in &outcome.report.warnings {
        eprintln!(
            "caduceus doctor --llm-probe: {}",
            neutralize_controls(warning)
        );
    }
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&outcome.report.to_json())?
        );
    } else {
        print!("{}", outcome.report.render_human_with_caps(caps.stdout));
    }
    if outcome.exit_code != 0 {
        std::process::exit(outcome.exit_code);
    }
    Ok(())
}

pub(super) fn run_doctor(
    json: bool,
    skip_canary: bool,
    canary_image: Option<String>,
    caps: TermCaps,
) -> CaduceusResult<()> {
    let config = Config::load_for_cli()?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|err| CaduceusError::Other(format!("build doctor runtime: {err}")))?;
    let mut report = runtime.block_on(readiness::run_live(&config));
    // Tick freshness: informational only — attached
    // after the mandatory verdict is assembled and never feeds it.
    report.tick_freshness = readiness::tick_freshness_report(&config);
    if !skip_canary {
        let image = canary_image.or_else(|| std::env::var("CADUCEUS_DOCTOR_CANARY_IMAGE").ok());
        let canary = runtime.block_on(run_canary(&config, &report, image));
        report.diagnostic_canary = Some(canary);
    } else {
        report.diagnostic_canary = Some(DiagnosticCanary {
            status: DiagnosticStatus::Skip,
            detail: "disabled by --skip-canary".to_string(),
        });
    }
    if let Err(err) = readiness::write_informational_report(&config.state_dir, &report) {
        eprintln!("caduceus doctor: could not write informational report: {err}");
    }
    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        print!(
            "{}",
            readiness::render_human_with_caps(&report, caps.stdout)
        );
    }
    if report.verdict == ReadinessVerdict::Unavailable {
        std::process::exit(1);
    }
    Ok(())
}

async fn run_canary(
    config: &Config,
    report: &caduceus::readiness::ReadinessReport,
    image: Option<String>,
) -> DiagnosticCanary {
    let Some(image) = image else {
        return DiagnosticCanary {
            status: DiagnosticStatus::Skip,
            detail:
                "no canary image configured (use --canary-image or CADUCEUS_DOCTOR_CANARY_IMAGE)"
                    .to_string(),
        };
    };
    if let Err(reason) = caduceus::config::validate_digest_image("canary_image", &image) {
        return DiagnosticCanary {
            status: DiagnosticStatus::Failure,
            detail: format!("invalid canary image: {reason}"),
        };
    }
    if report.verdict != ReadinessVerdict::Ready {
        return DiagnosticCanary {
            status: DiagnosticStatus::Skip,
            detail: "mandatory readiness is unavailable; canary was not attempted".to_string(),
        };
    }
    let Some(sandbox) = config.sandbox.as_ref() else {
        return DiagnosticCanary {
            status: DiagnosticStatus::Skip,
            detail: "OCI sandbox is not configured".to_string(),
        };
    };
    let mut canary_config = config.clone();
    let mut canary_sandbox = sandbox.clone();
    canary_sandbox.image = image;
    canary_sandbox.pull_policy = caduceus::config::OciPullPolicy::IfMissing;
    // Diagnostic canary must not inherit host secrets or sandbox egress.
    canary_sandbox.pass_env.clear();
    canary_sandbox.network = caduceus::config::SandboxNetwork::None;
    canary_config.sandbox = Some(canary_sandbox);

    let run_id = format!("doctor-canary-{}", uuid::Uuid::new_v4().simple());
    let canary_root = std::env::temp_dir().join(&run_id);
    canary_config.state_dir = canary_root.join("state");
    canary_config.repo_storage_root = canary_root.join("repos");
    canary_config.workdir_base = canary_root.join("workdirs");
    canary_config.log_path = canary_root.join("doctor-canary.log");
    let canary_paths = [
        canary_config.state_dir.clone(),
        canary_config.repo_storage_root.clone(),
        canary_config.workdir_base.clone(),
    ];
    if let Err(err) = canary_paths.iter().try_for_each(std::fs::create_dir_all) {
        return DiagnosticCanary {
            status: DiagnosticStatus::Failure,
            detail: format!("cannot create canary storage: {err}"),
        };
    }
    #[cfg(unix)]
    for path in &canary_paths {
        if let Err(err) =
            std::fs::set_permissions(path, std::os::unix::fs::PermissionsExt::from_mode(0o700))
        {
            let _ = std::fs::remove_dir_all(&canary_root);
            return DiagnosticCanary {
                status: DiagnosticStatus::Failure,
                detail: format!("cannot secure canary storage: {err}"),
            };
        }
    }
    let worktree = canary_config.workdir_base.join(&run_id);
    if let Err(err) = std::fs::create_dir_all(&worktree) {
        let _ = std::fs::remove_dir_all(&canary_root);
        return DiagnosticCanary {
            status: DiagnosticStatus::Failure,
            detail: format!("cannot create canary worktree: {err}"),
        };
    }
    let issue = match IssueKey::parse("caduceus/doctor#1") {
        Ok(issue) => issue,
        Err(err) => {
            let _ = std::fs::remove_dir_all(&canary_root);
            return DiagnosticCanary {
                status: DiagnosticStatus::Failure,
                detail: format!("cannot create canary issue key: {err}"),
            };
        }
    };
    let spec = ExecutorSpec {
        self_exe: std::env::current_exe().unwrap_or_else(|_| std::path::PathBuf::from("caduceus")),
        target: WorkTarget::Issue(IssueWorkTarget {
            key: issue,
            title: "OCI readiness canary".to_string(),
            body: "Diagnostic only".to_string(),
            labels: Vec::new(),
            branch_name: "doctor-canary".to_string(),
        }),
        worktree: worktree.clone(),
        run_id,
        context_json: "{}".to_string(),
        cancellation: tokio_util::sync::CancellationToken::new(),
    };
    let executor = OciExecutor::new(
        canary_config.clone(),
        std::sync::Arc::new(caduceus::infra::disk::DiskPressureGuard::from_config(
            &canary_config,
        )),
    );
    let outcome = executor.run(&spec).await;
    let issue_key = match &spec.target {
        WorkTarget::Issue(issue) => &issue.key,
        WorkTarget::PullRequest(_) => {
            return DiagnosticCanary {
                status: DiagnosticStatus::Failure,
                detail: "doctor canary only supports issue targets".to_string(),
            };
        }
    };
    let result = match outcome {
        Ok(outcome) => match caduceus::worker::parse_result_file(&outcome.result_path, issue_key) {
            Ok(result) => DiagnosticCanary {
                status: DiagnosticStatus::Pass,
                detail: format!("production path completed with {:?} result", result.status),
            },
            Err(err) => DiagnosticCanary {
                status: DiagnosticStatus::Failure,
                detail: format!("result artifact validation failed: {err}"),
            },
        },
        Err(err) => DiagnosticCanary {
            status: DiagnosticStatus::Failure,
            detail: format!("production path failed: {err}"),
        },
    };
    let _ = std::fs::remove_dir_all(canary_root);
    result
}
