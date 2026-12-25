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
    /// `~/.config/caduceus/config.yaml` was the only one present.
    Standalone,
}

/// Compute the list of files to consider, in order, given the two
/// optional inputs from the loader.
pub(crate) fn resolve_sources(
    env: Option<&Path>,
    standalone: Option<&Path>,
) -> CaduceusResult<Vec<(ResolvedSource, std::path::PathBuf)>> {
    let mut sources: Vec<(ResolvedSource, std::path::PathBuf)> = Vec::new();
    if let Some(path) = env {
        let expanded = expand_leading_tilde(path.to_path_buf());
        sources.push((ResolvedSource::ExplicitEnv, expanded));
    }
    if let Some(path) = standalone {
        sources.push((ResolvedSource::Standalone, path.to_path_buf()));
    }
    Ok(sources)
}

/// Read the raw configuration from the first successful candidate.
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

    for (source, path) in sources {
        match source {
            ResolvedSource::Standalone => {
                if !path.is_file() {
                    continue;
                }
                return load_raw_from(path);
            }
            ResolvedSource::ExplicitEnv => unreachable!(),
        }
    }

    Err(CaduceusError::Config(
        "no configuration source found (set $CADUCEUS_CONFIG or write ~/.config/caduceus/config.yaml)".to_string(),
    ))
}

/// Read a single configuration file. Detects the wrapped shape (a
/// top level ``caduceus:`` mapping) and rejects it before
/// deserialising into [`RawConfig`] (see `parse_raw_from_text`).
pub(crate) fn load_raw_from(path: &Path) -> CaduceusResult<RawConfig> {
    let text = std::fs::read_to_string(path).map_err(|err| {
        CaduceusError::Config(format!("failed to read {}: {err}", path.display()))
    })?;
    parse_raw_from_text(&text, path)
}

// The "no `caduceus:` section" signal is the typed
// `CaduceusError::ConfigMissingSection` variant (CAD-57 S3):
// both walks match on it directly, so no shared spelling
// between construction and match sites can drift.

/// Unwrap the caduceus section from a parsed document. The load
/// path rejects a wrapped document before deserialising (see
/// `parse_raw_from_text`); this unwrapping remains for the
/// `doctor --config-check` legacy-section probe, which lists a
/// wrapped file's contents alongside the wrapper finding. The
/// missing-section signal is the typed `ConfigMissingSection`
/// variant; all other error strings are the existing load-path
/// strings, unchanged.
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
        // Wrapped file: extract the ``caduceus:`` mapping.
        // `contains_key` above ⇒ `get` is `Some` on this same
        // immutable map; the `None` arm is unreachable but carries
        // the same typed signal (its former distinct wording was
        // never observable — CAD-57 S3 reachability check).
        let section = map
            .get("caduceus")
            .ok_or_else(|| CaduceusError::ConfigMissingSection {
                path: source_path.display().to_string(),
            })?;
        return Ok(section.clone());
    }
    // Standalone-shaped file: every top-level key is part of the
    // config.
    Ok(outer.clone())
}

// Fall-through detection at both walk sites matches on the
// `ConfigMissingSection` variant directly (no helper needed).

/// Read one file and return its unwrapped caduceus section.
/// Doctor legacy-section probe only: the load path rejects the
/// wrapped shape instead of unwrapping it.
pub fn read_config_section(path: &Path) -> CaduceusResult<serde_yaml::Value> {
    Ok(read_config_section_with_wrapper(path)?.0)
}

/// Read one file once and return its unwrapped caduceus section
/// together with whether it carried the cut `caduceus:` wrapper.
pub fn read_config_section_with_wrapper(path: &Path) -> CaduceusResult<(serde_yaml::Value, bool)> {
    let text = std::fs::read_to_string(path).map_err(|err| {
        CaduceusError::Config(format!("failed to read {}: {err}", path.display()))
    })?;
    let outer: serde_yaml::Value = serde_yaml::from_str(&text)?;
    let has_wrapper = document_has_caduceus_wrapper(&outer);
    let section = caduceus_section(&outer, path)?;
    Ok((section, has_wrapper))
}

/// Extract the env-to-sources resolution that
/// `Config::load_with_context` performs, so load and
/// `doctor --config-check` share precedence (`$CADUCEUS_CONFIG`
/// authoritative → `~/.config/caduceus/config.yaml`).
pub(crate) fn sources_from_env(
    env: &RawEnv,
) -> CaduceusResult<Vec<(ResolvedSource, std::path::PathBuf)>> {
    // 1. Resolve $CADUCEUS_CONFIG
    let env_path: Option<std::path::PathBuf> = env.caduceus_config.as_deref().map(PathBuf::from);

    // 2. Build standalone path ~/.config/caduceus/config.yaml
    let standalone_path: Option<std::path::PathBuf> = {
        let expanded = shellexpand::full("~/.config/caduceus/config.yaml")
            .map_err(|e| CaduceusError::Config(format!("cannot expand config path: {e}")))?;
        Some(PathBuf::from(expanded.as_ref()))
    };

    // 3. Resolve sources with the existing infrastructure
    resolve_sources(env_path.as_deref(), standalone_path.as_deref())
}

/// Read the unwrapped config section from the first successful
/// candidate in the env resolution chain. Candidate precedence
/// mirrors `load_raw_from_candidates`: an explicit
/// `$CADUCEUS_CONFIG` is authoritative (missing file = hard
/// error). This duplicates some of the raw loader's precedence
/// logic; the Phase 6 load-chain collapse should unify them.
pub fn load_config_section_from_env(
    env: &RawEnv,
) -> CaduceusResult<(std::path::PathBuf, serde_yaml::Value)> {
    let (path, section, _) = load_config_section_from_env_with_wrapper(env)?;
    Ok((path, section))
}

/// Like [`load_config_section_from_env`], plus whether the file
/// carried the cut `caduceus:` wrapper, read in the same pass.
pub fn load_config_section_from_env_with_wrapper(
    env: &RawEnv,
) -> CaduceusResult<(std::path::PathBuf, serde_yaml::Value, bool)> {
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
        let (section, has_wrapper) = read_config_section_with_wrapper(path)?;
        return Ok((path.clone(), section, has_wrapper));
    }

    for (source, path) in &sources {
        match source {
            ResolvedSource::Standalone => {
                if !path.is_file() {
                    continue;
                }
                let (section, has_wrapper) = read_config_section_with_wrapper(path)?;
                return Ok((path.clone(), section, has_wrapper));
            }
            ResolvedSource::ExplicitEnv => unreachable!(),
        }
    }

    Err(CaduceusError::Config(
        "no configuration source found (set $CADUCEUS_CONFIG or write ~/.config/caduceus/config.yaml)".to_string(),
    ))
}

pub(crate) fn parse_raw_from_text(text: &str, source_path: &Path) -> CaduceusResult<RawConfig> {
    let outer: serde_yaml::Value = serde_yaml::from_str(text)?;
    if document_has_caduceus_wrapper(&outer) {
        return Err(CaduceusError::Config(format!(
            "caduceus: {}",
            super::migration_3_0::CADUCEUS_WRAPPER_MESSAGE
        )));
    }
    if outer.as_mapping().is_none() {
        return Err(CaduceusError::Config(format!(
            "expected a YAML mapping at the root of {}",
            source_path.display()
        )));
    }
    // Flat file: deserialize from the original text so
    // ``deny_unknown_fields`` errors keep their current shape.
    let raw: RawConfig = serde_yaml::from_str(text)?;
    Ok(raw)
}

/// Whether a parsed document carries the cut top-level
/// `caduceus:` wrapper heading. Nested sections are unaffected.
pub(crate) fn document_has_caduceus_wrapper(outer: &serde_yaml::Value) -> bool {
    outer
        .as_mapping()
        .is_some_and(|map| map.contains_key("caduceus"))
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
