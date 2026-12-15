use super::{expand_leading_tilde, Config, RawConfig, RawEnv};

use std::path::{Path, PathBuf};

use crate::infra::error::{CaduceusError, CaduceusResult};

// Resolution chain

/// Where the configuration came from. Used in error messages so the
/// operator can tell which level of the chain produced the failure.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ResolvedSource {
    /// `$CADUCEUS_CONFIG` was set and pointed at this file.
    ExplicitEnv,
    /// `$HERMES_HOME/config.yaml` had a `caduceus:` section.
    HermesHome,
    /// `~/.config/caduceus/config.yaml` was the only one present.
    Standalone,
}

/// Compute the list of files to consider, in order, given the three
/// optional inputs from the loader.
pub(crate) fn resolve_sources(
    env: Option<&Path>,
    hermes: Option<&Path>,
    standalone: Option<&Path>,
) -> CaduceusResult<Vec<(ResolvedSource, std::path::PathBuf)>> {
    let mut sources: Vec<(ResolvedSource, std::path::PathBuf)> = Vec::new();
    if let Some(path) = env {
        let expanded = expand_leading_tilde(path.to_path_buf());
        sources.push((ResolvedSource::ExplicitEnv, expanded));
    }
    if let Some(hermes_home) = hermes {
        if hermes_home.as_os_str().is_empty() {
            return Err(CaduceusError::Config(
                "HERMES_HOME must not be empty".to_string(),
            ));
        }
        // Reject relative HERMES_HOME per the contract.
        if hermes_home.is_relative() {
            return Err(CaduceusError::Config(
                "HERMES_HOME must be an absolute path".to_string(),
            ));
        }
        sources.push((ResolvedSource::HermesHome, hermes_home.join("config.yaml")));
    }
    if let Some(path) = standalone {
        sources.push((ResolvedSource::Standalone, path.to_path_buf()));
    }
    Ok(sources)
}

/// Read the raw configuration from the first successful candidate.
/// Hermes files without a ``caduceus:`` section are skipped only when
/// a standalone source is also available.
pub(crate) fn load_raw_from_candidates(
    sources: &[(ResolvedSource, std::path::PathBuf)],
) -> CaduceusResult<RawConfig> {
    if sources.is_empty() {
        return Err(CaduceusError::Config(
            "no configuration source provided".to_string(),
        ));
    }

    // An explicit $CADUCEUS_CONFIG is an authoritative request — a
    // missing file is a hard error. The operator either meant for
    // that path to exist or set the variable by mistake.
    if let Some((ResolvedSource::ExplicitEnv, path)) = sources.first() {
        if !path.is_file() {
            return Err(CaduceusError::Config(format!(
                "$CADUCEUS_CONFIG points at {} but the file is missing",
                path.display()
            )));
        }
        return load_raw_from(path).map_err(|err| match err {
            CaduceusError::Yaml(yaml_err) => {
                CaduceusError::Config(format!("failed to parse {}: {yaml_err}", path.display()))
            }
            other => other,
        });
    }

    let mut standalone_seen = false;
    let mut hermes_seen_without_section = false;
    let mut last_missing_standalone: Option<&std::path::Path> = None;
    for (source, path) in sources {
        match source {
            ResolvedSource::HermesHome => {
                if !path.is_file() {
                    continue;
                }
                match load_raw_from(path) {
                    Ok(raw) => return Ok(raw),
                    Err(other) if is_missing_caduceus_section(&other) => {
                        // Hermes file present but no caduceus section.
                        // Per the task, fall through only if a
                        // standalone source also exists.
                        hermes_seen_without_section = true;
                    }
                    Err(other) => return Err(other),
                }
            }
            ResolvedSource::Standalone => {
                standalone_seen = true;
                if !path.is_file() {
                    last_missing_standalone = Some(path.as_path());
                    continue;
                }
                // If a previous Hermes file was missing the section,
                // we still want the standalone file to take over.
                return load_raw_from(path);
            }
            ResolvedSource::ExplicitEnv => unreachable!(),
        }
    }

    if hermes_seen_without_section && !standalone_seen {
        return Err(CaduceusError::Config(
            "Hermes config has no 'caduceus:' section and no standalone config was found"
                .to_string(),
        ));
    }
    if hermes_seen_without_section {
        // Standalone was configured but the file was missing — surface
        // that explicitly so the operator can fix it.
        let path = last_missing_standalone
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "<unset>".to_string());
        return Err(CaduceusError::Config(format!(
            "Hermes config has no 'caduceus:' section and standalone config {path} is missing"
        )));
    }

    Err(CaduceusError::Config(
        "no configuration source found (set $CADUCEUS_CONFIG, $HERMES_HOME, or write ~/.config/caduceus/config.yaml)".to_string(),
    ))
}

/// Read a single configuration file. Detects the Hermes shape (a top
/// level ``caduceus:`` mapping) and unwraps it before deserialising
/// into [`RawConfig`].
pub(crate) fn load_raw_from(path: &Path) -> CaduceusResult<RawConfig> {
    let text = std::fs::read_to_string(path).map_err(|err| {
        CaduceusError::Config(format!("failed to read {}: {err}", path.display()))
    })?;
    parse_raw_from_text(&text, path)
}

/// Needles for the "no `caduceus:` section" errors produced by
/// [`caduceus_section`]. Both the loader
/// (`load_raw_from_candidates`) and `doctor --config-check`
/// (`load_config_section_from_env`) substring-match these to
/// decide fall-through to the standalone candidate, so the
/// construction sites below and the match sites must share one
/// spelling.
const SECTION_MISSING_NEEDLE: &str = "missing 'caduceus:' section";
const SECTION_ABSENT_NEEDLE: &str = "has no 'caduceus:' section";

/// Unwrap the caduceus section from a parsed document. Shared by
/// the load path and `doctor --config-check` so both see the same
/// shape. Error strings are the existing load-path strings,
/// unchanged.
pub(crate) fn caduceus_section(
    outer: &serde_yaml::Value,
    source_path: &Path,
) -> CaduceusResult<serde_yaml::Value> {
    let map = outer.as_mapping().ok_or_else(|| {
        CaduceusError::Config(format!(
            "expected a YAML mapping at the root of {}",
            source_path.display()
        ))
    })?;
    if map.contains_key("caduceus") {
        // Hermes-shaped file: extract the ``caduceus:`` mapping.
        let section = map.get("caduceus").ok_or_else(|| {
            CaduceusError::Config(format!(
                "{} in {}",
                SECTION_MISSING_NEEDLE,
                source_path.display()
            ))
        })?;
        return Ok(section.clone());
    }
    // Standalone-shaped file: every top-level key is part of the
    // config. Detect Hermes-style keys (which the contract expects
    // on the same host) and treat the missing ``caduceus:``
    // section as an explicit error rather than a parse failure.
    for key in map.keys() {
        if let Some(name) = key.as_str() {
            if matches!(
                name,
                "model"
                    | "agent"
                    | "providers"
                    | "tools"
                    | "memory"
                    | "cron"
                    | "platforms"
                    | "gateway"
                    | "secrets"
                    | "voice"
                    | "mcp"
                    | "tts"
            ) {
                return Err(CaduceusError::Config(format!(
                    "Hermes config at {} {}",
                    source_path.display(),
                    SECTION_ABSENT_NEEDLE
                )));
            }
        }
    }
    Ok(outer.clone())
}

/// Sentinel substrings identifying "Hermes file without a
/// `caduceus:` section" errors. Defined once here and used at both
/// the construction sites (`caduceus_section`) and the two walk
/// sites that fall through to the standalone candidate, so a
/// rewording cannot silently break the fall-through.
fn is_missing_caduceus_section(err: &CaduceusError) -> bool {
    matches!(err, CaduceusError::Config(msg)
        if msg.contains(SECTION_MISSING_NEEDLE) || msg.contains(SECTION_ABSENT_NEEDLE))
}

/// Read one file and return its unwrapped caduceus section.
pub fn read_config_section(path: &Path) -> CaduceusResult<serde_yaml::Value> {
    let text = std::fs::read_to_string(path).map_err(|err| {
        CaduceusError::Config(format!("failed to read {}: {err}", path.display()))
    })?;
    let outer: serde_yaml::Value = serde_yaml::from_str(&text)?;
    caduceus_section(&outer, path)
}

/// Extract the env-to-sources resolution that
/// `Config::load_with_context` performs, so load and
/// `doctor --config-check` share precedence (`$CADUCEUS_CONFIG`
/// authoritative → `$HERMES_HOME/config.yaml` →
/// `~/.config/caduceus/config.yaml`).
pub(crate) fn sources_from_env(
    env: &RawEnv,
) -> CaduceusResult<Vec<(ResolvedSource, std::path::PathBuf)>> {
    // 1. Resolve $CADUCEUS_CONFIG
    let env_path: Option<std::path::PathBuf> = env.caduceus_config.as_deref().map(PathBuf::from);

    // 2. Resolve and validate $HERMES_HOME
    let hermes_path: Option<std::path::PathBuf> = match env.hermes_home.as_deref() {
        Some("") => {
            return Err(CaduceusError::Config(
                "HERMES_HOME must not be empty".to_string(),
            ));
        }
        Some(raw) => {
            let p = PathBuf::from(raw);
            if p.is_relative() {
                return Err(CaduceusError::Config(
                    "HERMES_HOME must be an absolute path".to_string(),
                ));
            }
            Some(p)
        }
        None => None,
    };

    // 3. Build standalone path ~/.config/caduceus/config.yaml
    let standalone_path: Option<std::path::PathBuf> = {
        let expanded = shellexpand::full("~/.config/caduceus/config.yaml")
            .map_err(|e| CaduceusError::Config(format!("cannot expand config path: {e}")))?;
        Some(PathBuf::from(expanded.as_ref()))
    };

    // 4. Resolve sources with the existing infrastructure
    resolve_sources(
        env_path.as_deref(),
        hermes_path.as_deref(),
        standalone_path.as_deref(),
    )
}

/// Read the unwrapped config section from the first successful
/// candidate in the env resolution chain. Candidate precedence
/// mirrors `load_raw_from_candidates`: an explicit
/// `$CADUCEUS_CONFIG` is authoritative (missing file = hard
/// error); a Hermes candidate without a `caduceus:` section is
/// skipped only when a standalone source also exists. This
/// duplicates some of the raw loader's precedence logic; the
/// Phase 6 load-chain collapse should unify them.
pub fn load_config_section_from_env(
    env: &RawEnv,
) -> CaduceusResult<(std::path::PathBuf, serde_yaml::Value)> {
    let sources = sources_from_env(env)?;
    if sources.is_empty() {
        return Err(CaduceusError::Config(
            "no configuration source provided".to_string(),
        ));
    }

    if let Some((ResolvedSource::ExplicitEnv, path)) = sources.first() {
        if !path.is_file() {
            return Err(CaduceusError::Config(format!(
                "$CADUCEUS_CONFIG points at {} but the file is missing",
                path.display()
            )));
        }
        let section = read_config_section(path)?;
        return Ok((path.clone(), section));
    }

    let mut standalone_seen = false;
    let mut hermes_seen_without_section = false;
    let mut last_missing_standalone: Option<&std::path::Path> = None;
    for (source, path) in &sources {
        match source {
            ResolvedSource::HermesHome => {
                if !path.is_file() {
                    continue;
                }
                match read_config_section(path) {
                    Ok(section) => return Ok((path.clone(), section)),
                    Err(other) if is_missing_caduceus_section(&other) => {
                        hermes_seen_without_section = true;
                    }
                    Err(other) => return Err(other),
                }
            }
            ResolvedSource::Standalone => {
                standalone_seen = true;
                if !path.is_file() {
                    last_missing_standalone = Some(path.as_path());
                    continue;
                }
                let section = read_config_section(path)?;
                return Ok((path.clone(), section));
            }
            ResolvedSource::ExplicitEnv => unreachable!(),
        }
    }

    if hermes_seen_without_section && !standalone_seen {
        return Err(CaduceusError::Config(
            "Hermes config has no 'caduceus:' section and no standalone config was found"
                .to_string(),
        ));
    }
    if hermes_seen_without_section {
        let path = last_missing_standalone
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "<unset>".to_string());
        return Err(CaduceusError::Config(format!(
            "Hermes config has no 'caduceus:' section and standalone config {path} is missing"
        )));
    }

    Err(CaduceusError::Config(
        "no configuration source found (set $CADUCEUS_CONFIG, $HERMES_HOME, or write ~/.config/caduceus/config.yaml)".to_string(),
    ))
}

pub(crate) fn parse_raw_from_text(text: &str, source_path: &Path) -> CaduceusResult<RawConfig> {
    let outer: serde_yaml::Value = serde_yaml::from_str(text)?;
    let section = caduceus_section(&outer, source_path)?;
    if outer
        .as_mapping()
        .is_some_and(|map| map.contains_key("caduceus"))
    {
        // Hermes-shaped file: extract the ``caduceus:`` mapping.
        let raw: RawConfig = serde_yaml::from_value(section)?;
        return Ok(raw);
    }
    // Standalone-shaped file: deserialize from the original text
    // so ``deny_unknown_fields`` errors keep their current shape;
    // ``caduceus_section`` above has already rejected Hermes-style
    // roots without a section.
    let raw: RawConfig = serde_yaml::from_str(text)?;
    Ok(raw)
}

/// Apply ``CADUCEUS_DRY_RUN`` to a parsed Config.
pub(crate) fn apply_dry_run_env(cfg: &mut Config, value: &str) -> CaduceusResult<()> {
    let normalized = value.trim().to_ascii_lowercase();
    match normalized.as_str() {
        "1" | "true" | "yes" => cfg.dry_run = true,
        "0" | "false" | "no" => cfg.dry_run = false,
        _ => {
            return Err(CaduceusError::Config(format!(
                "CADUCEUS_DRY_RUN must be one of 1/true/yes/0/false/no (got {value:?})"
            )));
        }
    }
    Ok(())
}
