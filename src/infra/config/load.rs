use super::{expand_leading_tilde, Config, RawConfig, RawEnv};

use std::path::{Path, PathBuf};

use crate::infra::error::{CaduceusError, CaduceusResult};

/// Where the configuration came from. Used in error messages so the
/// operator can tell which level of the chain produced the failure.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ResolvedSource {
    /// `$CADUCEUS_CONFIG` was set and pointed at this file.
    ExplicitEnv,
    /// `~/.config/caduceus/config.yaml` was the only one present.
    Standalone,
}

/// Compute the list of files to consider, in order, given the two
/// optional inputs from the loader.
pub(crate) fn resolve_sources(
    env: Option<&Path>,
    standalone: Option<&Path>,
) -> CaduceusResult<Vec<(ResolvedSource, PathBuf)>> {
    let mut sources: Vec<(ResolvedSource, PathBuf)> = Vec::new();
    if let Some(path) = env {
        let expanded = expand_leading_tilde(path.to_path_buf());
        sources.push((ResolvedSource::ExplicitEnv, expanded));
    }
    if let Some(path) = standalone {
        sources.push((ResolvedSource::Standalone, path.to_path_buf()));
    }
    Ok(sources)
}

/// Resolve the active config candidate from `sources`.
/// An explicit `$CADUCEUS_CONFIG` is authoritative (missing file is a hard error).
fn select_source(
    sources: &[(ResolvedSource, PathBuf)],
) -> CaduceusResult<(ResolvedSource, PathBuf)> {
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
        return Ok((ResolvedSource::ExplicitEnv, path.clone()));
    }

    for (source, path) in sources {
        match source {
            ResolvedSource::Standalone => {
                if path.is_file() {
                    return Ok((ResolvedSource::Standalone, path.clone()));
                }
            }
            ResolvedSource::ExplicitEnv => unreachable!(),
        }
    }

    Err(CaduceusError::Config(
        "no configuration source found (set $CADUCEUS_CONFIG or write ~/.config/caduceus/config.yaml)".to_string(),
    ))
}

/// Read the raw configuration from the first successful candidate.
pub(crate) fn load_raw_from_candidates(
    sources: &[(ResolvedSource, PathBuf)],
) -> CaduceusResult<RawConfig> {
    let (source, path) = select_source(sources)?;
    let result = load_raw_from(&path);
    if source == ResolvedSource::ExplicitEnv {
        return result.map_err(|err| match err {
            CaduceusError::Yaml(yaml_err) => {
                CaduceusError::Config(format!("failed to parse {}: {yaml_err}", path.display()))
            }
            other => other,
        });
    }
    result
}

/// Read and parse a single flat configuration file into [`RawConfig`].
pub fn load_raw_from(path: &Path) -> CaduceusResult<RawConfig> {
    let text = std::fs::read_to_string(path).map_err(|err| {
        CaduceusError::Config(format!("failed to read {}: {err}", path.display()))
    })?;
    parse_raw_from_text(&text, path)
}

/// Read one flat config file and return its root YAML mapping.
pub fn read_config_section(path: &Path) -> CaduceusResult<serde_yaml::Value> {
    let text = std::fs::read_to_string(path).map_err(|err| {
        CaduceusError::Config(format!("failed to read {}: {err}", path.display()))
    })?;
    let outer: serde_yaml::Value = serde_yaml::from_str(&text)?;
    if outer.as_mapping().is_none() {
        return Err(CaduceusError::Config(format!(
            "expected a YAML mapping at the root of {}",
            path.display()
        )));
    }
    Ok(outer)
}

/// Extract the env-to-sources resolution that `Config::load_with_context`
/// performs, so load and `doctor --config-check` share precedence
/// (`$CADUCEUS_CONFIG` authoritative → `~/.config/caduceus/config.yaml`).
pub(crate) fn sources_from_env(env: &RawEnv) -> CaduceusResult<Vec<(ResolvedSource, PathBuf)>> {
    let env_path: Option<PathBuf> = env.caduceus_config.as_deref().map(PathBuf::from);
    let standalone_path: Option<PathBuf> = {
        let expanded = shellexpand::full("~/.config/caduceus/config.yaml")
            .map_err(|e| CaduceusError::Config(format!("cannot expand config path: {e}")))?;
        Some(PathBuf::from(expanded.as_ref()))
    };
    resolve_sources(env_path.as_deref(), standalone_path.as_deref())
}

/// Read the flat config mapping from the first active candidate in the
/// env resolution chain.
pub fn load_config_section_from_env(env: &RawEnv) -> CaduceusResult<(PathBuf, serde_yaml::Value)> {
    let sources = sources_from_env(env)?;
    let (_, path) = select_source(&sources)?;
    let section = read_config_section(&path)?;
    Ok((path, section))
}

/// Resolve the active config path from the env chain and parse its flat
/// [`RawConfig`] shape without running token or runtime resolution.
pub fn load_raw_from_env(env: &RawEnv) -> CaduceusResult<(PathBuf, RawConfig)> {
    let sources = sources_from_env(env)?;
    let (source, path) = select_source(&sources)?;
    let raw = match load_raw_from(&path) {
        Ok(raw) => raw,
        Err(CaduceusError::Yaml(yaml_err)) if source == ResolvedSource::ExplicitEnv => {
            return Err(CaduceusError::Config(format!(
                "failed to parse {}: {yaml_err}",
                path.display()
            )));
        }
        Err(err) => return Err(err),
    };
    Ok((path, raw))
}

/// Parse flat config YAML text into [`RawConfig`]. Fails if the root is
/// not a YAML mapping, if any unknown key is present (via
/// `#[serde(deny_unknown_fields)]`), or if `github_token` is set in YAML.
pub fn parse_raw_from_text(text: &str, source_path: &Path) -> CaduceusResult<RawConfig> {
    let outer: serde_yaml::Value = serde_yaml::from_str(text)?;
    if outer.as_mapping().is_none() {
        return Err(CaduceusError::Config(format!(
            "expected a YAML mapping at the root of {}",
            source_path.display()
        )));
    }
    let raw: RawConfig = serde_yaml::from_str(text)?;
    if raw.github_token.is_some() {
        return Err(CaduceusError::Config(
            super::token::GITHUB_TOKEN_RUNG_REMOVED_MESSAGE.to_string(),
        ));
    }
    Ok(raw)
}

/// Apply `CADUCEUS_DRY_RUN` to a parsed Config.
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
