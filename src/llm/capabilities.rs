//! Persisted LLM capability rows (`<state_dir>/llm-capabilities.json`):
//! the probe's per-(origin, model) verdicts, stored 0600 and written
//! atomically. The file is a regenerable cache — corrupt, oversize,
//! or hand-edited content loads as an empty cache (invalid rows
//! dropped whole), never as a wedge. A future `schema` value loads
//! empty *and refuses persist*, so an older binary's flush can never
//! overwrite a newer binary's rows (rollback interop).
//!
//! The API key never appears here: rows are keyed by a one-way
//! derivation whose only key-derived input is a truncated SHA-256
//! fingerprint, itself stored nowhere.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use url::Url;

use crate::infra::error::{CaduceusError, CaduceusResult};
use crate::infra::install::atomic_write_0600;
use crate::llm::client::LADDER_VERSION;

/// Envelope `schema` value this writer emits.
pub const CAPABILITIES_SCHEMA: u32 = 1;
/// Probe-matrix version persisted in the envelope; bumped when the
/// probe's judging or tier walk changes meaning.
pub const PROBE_VERSION: u32 = 1;
/// Capabilities file name inside the operator state dir.
pub const CAPABILITIES_FILE_NAME: &str = "llm-capabilities.json";
/// Load size cap: a larger file is treated as an empty cache (with
/// a warning), never folded into memory unboundedly.
pub const MAX_CAPABILITIES_FILE_BYTES: u64 = 1_048_576;

/// Per-tier structured-output verdict.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TierVerdict {
    Pass,
    /// Gateway returned 200 with content that ignored the requested
    /// structured shape (typed decode failed on prose).
    FailDrop,
    /// Gateway rejected the tier loudly (schema-shaped 400) or the
    /// call terminally errored.
    FailLoud,
    #[default]
    Unprobed,
}

/// Auto tool-call verdict (the `fail_drop`/`fail_loud` split does
/// not apply to auto mode).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AutoToolsVerdict {
    Pass,
    Fail,
    #[default]
    Unprobed,
}

/// Parallel-tool-call probe classes (manual-spike territory; the
/// automated probe leaves this `unprobed`).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ParallelToolsVerdict {
    OmittedOk,
    FalseOk,
    DropParallel,
    Conflict,
    #[default]
    Unprobed,
}

/// Whether replies carried provider usage.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UsageShape {
    Reported,
    Absent,
    #[default]
    Unprobed,
}

/// Thinking-mode class deposited by the manual S2 loop via
/// `doctor --llm-probe --record-thinking`. The non-applicable
/// value is spelled `n_a_thinking` everywhere (stored form, clap
/// variant, JSON output).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThinkingClass {
    Safe,
    NeedsPreservation,
    SilentOff,
    Incompatible,
    #[serde(rename = "n_a_thinking")]
    NaThinking,
    #[default]
    Unprobed,
}

/// Provenance of the row's verdicts.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub enum RowSource {
    #[serde(rename = "probe")]
    #[default]
    Probe,
    #[serde(rename = "live")]
    Live,
    #[serde(rename = "probe+live")]
    ProbeLive,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct StructuredVerdicts {
    pub strict: TierVerdict,
    pub non_strict: TierVerdict,
    pub json_object: TierVerdict,
    pub forced_tool: TierVerdict,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct ToolsVerdicts {
    pub auto: AutoToolsVerdict,
    pub forced: TierVerdict,
    pub parallel: ParallelToolsVerdict,
}

/// One persisted capability row.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CapabilityRow {
    /// Normalised origin (`scheme://host[:port][/path]`, trailing
    /// slash trimmed); validated on load, never trusted raw.
    pub origin: String,
    /// Exact configured model string.
    pub model: String,
    pub structured: StructuredVerdicts,
    /// Params observed silently dropped by the gateway (probe
    /// only), allowlist-shaped before persist.
    pub dropped_params: Vec<String>,
    /// Probe-effective ladder level (0 strict … 3 text).
    pub ladder_level: u8,
    /// Highest level live traffic has bumped to since the probe
    /// (reset to `ladder_level` by every fresh probe).
    pub live_level: u8,
    pub tools: ToolsVerdicts,
    /// Subset of `none,low,medium,high` reasoning efforts the
    /// gateway accepted when probed.
    pub effort_ok: Vec<String>,
    pub thinking: ThinkingClass,
    pub usage_shape: UsageShape,
    pub source: RowSource,
    /// RFC3339 probe time.
    pub probed_at: String,
    /// RFC3339 time of the last live bump that raised the
    /// effective level, when any.
    pub live_bumped_at: Option<String>,
    /// HTTP sends the producing probe spent on this row.
    pub attempts: u64,
    /// Cross-run FAIL-DROP suspect strikes (saturating at 2).
    /// Defined and written zeroed by the probe; populated only by
    /// the persistence follow-on. Never an input to probe exit
    /// codes in this wave.
    pub suspect_strikes: u8,
    pub suspect_first_at: Option<String>,
    pub suspect_last_at: Option<String>,
}

impl CapabilityRow {
    /// Effective ladder level: live bumps only ever lower
    /// capability, so the effective level is the max of the probe
    /// level and the live level, clamped to the text rung.
    pub fn effective_level(&self) -> u8 {
        self.ladder_level.max(self.live_level).min(3)
    }

    /// Load-time validation: a hand-edited or partially-valid row
    /// is dropped whole, never partially trusted.
    fn is_valid(&self) -> bool {
        self.ladder_level <= 3
            && self.live_level <= 3
            && self.suspect_strikes <= 2
            && rfc3339_shape_ok(&self.probed_at)
            && self.live_bumped_at.as_deref().is_none_or(rfc3339_shape_ok)
            && self
                .suspect_first_at
                .as_deref()
                .is_none_or(rfc3339_shape_ok)
            && self.suspect_last_at.as_deref().is_none_or(rfc3339_shape_ok)
            && normalise_origin(&self.origin).as_deref() == Some(self.origin.as_str())
            && self
                .dropped_params
                .iter()
                .all(|param| param_shape_ok(param))
            && self
                .effort_ok
                .iter()
                .all(|effort| matches!(effort.as_str(), "none" | "low" | "medium" | "high"))
    }
}

/// The persisted envelope at `<state_dir>/llm-capabilities.json`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CapabilitiesFile {
    pub schema: u32,
    pub ladder_version: u32,
    pub probe_version: u32,
    pub rows: BTreeMap<String, CapabilityRow>,
}

impl CapabilitiesFile {
    pub fn empty() -> Self {
        Self {
            schema: CAPABILITIES_SCHEMA,
            ladder_version: LADDER_VERSION,
            probe_version: PROBE_VERSION,
            rows: BTreeMap::new(),
        }
    }

    /// Probe-write semantics: the fresh probe row replaces any
    /// incumbent for its model wholesale (strikes and live level
    /// reset by construction of the incoming row), and rows for
    /// foreign origins are pruned. Same-origin rows for other
    /// models survive.
    pub fn apply_probe_row(&mut self, key: String, row: CapabilityRow) {
        let origin = row.origin.clone();
        self.rows.retain(|_, existing| existing.origin == origin);
        self.schema = CAPABILITIES_SCHEMA;
        self.ladder_version = LADDER_VERSION;
        self.probe_version = PROBE_VERSION;
        self.rows.insert(key, row);
    }
}

/// `<state_dir>/llm-capabilities.json`.
pub fn capabilities_path(state_dir: &Path) -> PathBuf {
    state_dir.join(CAPABILITIES_FILE_NAME)
}

// ---------------------------------------------------------------------
// Tick seeding + coalesced flush (#503)
// ---------------------------------------------------------------------

/// Raise `live_level` on a tick-side row copy, stamping the bump
/// and flipping probe provenance to `probe+live` when the tick
/// is the first to raise it.
fn raise_live_level(row: &mut CapabilityRow, target: u8, now: &str) {
    let target = target.min(3);
    if target > row.live_level {
        row.live_level = target;
        row.live_bumped_at = Some(now.to_string());
        if row.source == RowSource::Probe {
            row.source = RowSource::ProbeLive;
        }
    }
}

/// Apply one run's finder strike signal to a tick-side row copy.
///
/// Blind and saturating: `signal_count > 0` records exactly one
/// strike event per run (the count magnitude never adds), capped
/// at 2. The second strike raises the live level one rung above
/// the probe level (clamped to the text rung) — it never
/// ratchets further on later signals. `now` is the injected
/// RFC3339 stamp; later signals move `suspect_last_at` only.
pub fn apply_strike(row: &mut CapabilityRow, signal_count: u32, now: &str) {
    if signal_count == 0 {
        return;
    }
    row.suspect_strikes = row.suspect_strikes.saturating_add(1).min(2);
    if row.suspect_first_at.is_none() {
        row.suspect_first_at = Some(now.to_string());
    }
    row.suspect_last_at = Some(now.to_string());
    if row.suspect_strikes == 2 {
        let rung = row.ladder_level.saturating_add(1).min(3);
        raise_live_level(row, rung, now);
    }
}

/// Seeded ladder level for one configured model, resolved ONLY
/// through the derivation key for the normalised origin and the
/// current key fingerprint. Rows orphaned by key rotation are
/// unreachable here by construction — never by origin+model
/// string scan.
pub fn seeded_level(
    file: &CapabilitiesFile,
    origin_normalised: &str,
    fingerprint: &str,
    model: &str,
) -> Option<u8> {
    let key = row_key(origin_normalised, model, fingerprint);
    file.rows.get(&key).map(CapabilityRow::effective_level)
}

/// Seeded ladder levels for a run's finder + verifier models,
/// in dispatch order, keeping only models with a resolvable
/// row. Origin normalisation, key fingerprint, verifier
/// fallback/dedup, and derivation-keyed lookup all happen
/// here so every seeding arm (in-process tick, OCI envelope)
/// derives identical seeds from the same loaded file (#905).
/// An unnormalisable origin seeds nothing.
pub fn seeded_levels(
    file: &CapabilitiesFile,
    base_url: Option<&str>,
    api_key: Option<&str>,
    finder_model: &str,
    verifier_model: Option<&str>,
) -> Vec<(String, u8)> {
    let Some(origin) = base_url.and_then(normalise_origin) else {
        return Vec::new();
    };
    let fingerprint = key_fingerprint(api_key);
    let mut models = vec![finder_model.to_string()];
    if let Some(verifier) = verifier_model
        .map(str::trim)
        .filter(|verifier| !verifier.is_empty())
    {
        if verifier != finder_model {
            models.push(verifier.to_string());
        }
    }
    models
        .into_iter()
        .filter_map(|model| {
            seeded_level(file, &origin, &fingerprint, &model).map(|level| (model, level))
        })
        .collect()
}

/// One configured model's tick-side state: the row loaded at
/// seed time (`None` on cold start), the client ladder readback
/// at flush, and the run's strike signal.
#[derive(Clone, Debug)]
pub struct TickCapabilityEntry {
    pub key: String,
    pub origin: String,
    pub model: String,
    pub loaded_row: Option<CapabilityRow>,
    pub live_level: u8,
    pub strike_signal: u32,
    pub now: String,
}

/// Cold-start row fabricated when live traffic bumped a model
/// that has no loaded row: honest live provenance — every
/// verdict unprobed, probe level 0, born at the bump.
fn fabricated_live_row(entry: &TickCapabilityEntry) -> CapabilityRow {
    CapabilityRow {
        origin: entry.origin.clone(),
        model: entry.model.clone(),
        structured: StructuredVerdicts::default(),
        dropped_params: Vec::new(),
        ladder_level: 0,
        live_level: 0,
        tools: ToolsVerdicts::default(),
        effort_ok: Vec::new(),
        thinking: ThinkingClass::Unprobed,
        usage_shape: UsageShape::Unprobed,
        source: RowSource::Live,
        probed_at: entry.now.clone(),
        live_bumped_at: None,
        attempts: 0,
        suspect_strikes: 0,
        suspect_first_at: None,
        suspect_last_at: None,
    }
}

/// Scope one run's strike signal to the finder-model entry
/// only (REV524-F4): the signal describes finder decode
/// behaviour, so the verifier model's entry — and every other
/// seeded entry — is forced to zero before the flush merge.
/// The verifier row's strikes therefore never move on a
/// finder signal.
pub fn apply_finder_strike_scope(
    entries: &mut [TickCapabilityEntry],
    finder_model: &str,
    strike_signal: u32,
) {
    for entry in entries.iter_mut() {
        entry.strike_signal = if entry.model == finder_model {
            strike_signal
        } else {
            0
        };
    }
}

/// Field-scoped merge of tick-side entries into the stored file
/// re-read at flush. Returns `None` when the stored file's
/// schema is newer than this binary supports (persist refused —
/// the tombstone rule; the caller warns and leaves the file
/// untouched).
///
/// Per seeded key: a stored row probed later than the tick's
/// loaded row wins wholesale (the probe reset is never
/// resurrected over). Otherwise every field comes from the
/// stored row except the live/strike channels, which merge
/// max-wins (live level, strikes) with timestamps taken from
/// the winning side. Rows the tick never seeded — foreign
/// origins, other models, mid-tick probe writes — survive
/// byte-identical: the tick flush never prunes.
pub fn merge_tick_flush(
    stored: &LoadedCapabilities,
    entries: &[TickCapabilityEntry],
) -> Option<CapabilitiesFile> {
    if stored.unknown_schema {
        return None;
    }
    let mut merged = stored.file.clone();
    merged.schema = CAPABILITIES_SCHEMA;
    merged.ladder_version = LADDER_VERSION;
    merged.probe_version = PROBE_VERSION;
    for entry in entries {
        // Build the tick-side row: loaded copy with this run's
        // live readback and strike applied, or a fabricated
        // live row when the run actually bumped/striked a
        // model with no loaded row.
        let mut tick_row = match &entry.loaded_row {
            Some(row) => row.clone(),
            None => {
                if entry.live_level == 0 && entry.strike_signal == 0 {
                    continue;
                }
                fabricated_live_row(entry)
            }
        };
        raise_live_level(&mut tick_row, entry.live_level, &entry.now);
        apply_strike(&mut tick_row, entry.strike_signal, &entry.now);
        tick_row.live_level = tick_row.live_level.min(3);
        tick_row.suspect_strikes = tick_row.suspect_strikes.min(2);

        match merged.rows.get(&entry.key) {
            None => {
                merged.rows.insert(entry.key.clone(), tick_row);
            }
            Some(stored_row) => {
                // `probed_at` stamps are uniform RFC3339 UTC
                // (`%Y-%m-%dT%H:%M:%SZ`) from every writer and
                // shape-validated at load, so lexicographic
                // order is chronological order.
                if stored_row.probed_at > tick_row.probed_at {
                    continue;
                }
                let mut combined = stored_row.clone();
                combined.live_level = stored_row.live_level.max(tick_row.live_level).min(3);
                combined.suspect_strikes = stored_row
                    .suspect_strikes
                    .max(tick_row.suspect_strikes)
                    .min(2);
                combined.suspect_first_at = if stored_row.suspect_strikes
                    >= tick_row.suspect_strikes
                    && stored_row.suspect_first_at.is_some()
                {
                    stored_row.suspect_first_at.clone()
                } else {
                    tick_row.suspect_first_at.clone()
                };
                combined.suspect_last_at = if tick_row.suspect_strikes > stored_row.suspect_strikes
                {
                    tick_row.suspect_last_at.clone()
                } else {
                    stored_row.suspect_last_at.clone()
                };
                combined.live_bumped_at = if tick_row.live_level > stored_row.live_level {
                    tick_row.live_bumped_at.clone()
                } else {
                    stored_row.live_bumped_at.clone()
                };
                if combined.live_level > stored_row.live_level
                    && stored_row.source == RowSource::Probe
                {
                    combined.source = RowSource::ProbeLive;
                }
                merged.rows.insert(entry.key.clone(), combined);
            }
        }
    }
    Some(merged)
}

/// Truncated key fingerprint: first 16 hex chars of
/// `sha256(resolved_api_key)`, or the fixed `"nokey"` sentinel when
/// no key is configured. Derivation-internal only — stored
/// nowhere, displayed nowhere. This is a cache-row keying
/// fingerprint, not credential verification or password storage:
/// a fast hash is appropriate because producing a colliding
/// fingerprint already requires possessing a victim key.
pub fn key_fingerprint(api_key: Option<&str>) -> String {
    match api_key {
        Some(key) if !key.is_empty() => {
            let digest = Sha256::digest(key.as_bytes()); // codeql[rust/weak-sensitive-data-hashing]
            hex_encode(&digest[..8])
        }
        _ => "nokey".to_string(),
    }
}

/// Row key: hex `sha256(origin ‖ 0x00 ‖ model ‖ 0x00 ‖
/// ladder_version_be ‖ 0x00 ‖ key_fingerprint)`. The NUL
/// separators keep field boundaries unambiguous; `ENGINE_VERSION`
/// is provenance only and never an input.
pub fn row_key(origin_normalised: &str, model: &str, fingerprint: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(origin_normalised.as_bytes());
    hasher.update([0u8]);
    hasher.update(model.as_bytes());
    hasher.update([0u8]);
    hasher.update(LADDER_VERSION.to_be_bytes());
    hasher.update([0u8]);
    hasher.update(fingerprint.as_bytes());
    hex_encode(&hasher.finalize())
}

/// Normalise a configured base URL into the stored/keyed origin:
/// scheme + host + port + path with the trailing slash trimmed,
/// via the parsed `Url` (default ports elided, host lowercased).
/// `None` when the value is not a clean http(s) gateway base (no
/// userinfo, query, or fragment; a host is required).
pub fn normalise_origin(raw: &str) -> Option<String> {
    let url = Url::parse(raw.trim()).ok()?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return None;
    }
    let mut normalised = format!("{}://{}", url.scheme(), url.host_str()?);
    if let Some(port) = url.port() {
        normalised.push_str(&format!(":{port}"));
    }
    normalised.push_str(url.path().trim_end_matches('/'));
    Some(normalised)
}

/// Display origin: scheme + host + port only, rendered from the
/// parsed `Url` — never the raw stored or configured string, so a
/// deployment path segment (or a hand-edited userinfo/query) can
/// never reach operator output.
pub fn display_origin(origin: &str) -> String {
    match Url::parse(origin) {
        Ok(url) => {
            let mut display = format!("{}://{}", url.scheme(), url.host_str().unwrap_or("?"));
            if let Some(port) = url.port() {
                display.push_str(&format!(":{port}"));
            }
            display
        }
        Err(_) => "<invalid origin>".to_string(),
    }
}

/// RFC3339 shape gate for row timestamps: a row whose timestamps
/// do not parse drops whole at load, so a hand-edited timestamp
/// string can never reach a display surface verbatim.
fn rfc3339_shape_ok(value: &str) -> bool {
    chrono::DateTime::parse_from_rfc3339(value).is_ok()
}

/// Allowlist shape for persisted `dropped_params` entries:
/// `^[a-z0-9_.\-]{1,64}$`. Non-matching entries are dropped and
/// counted, never stored or displayed verbatim.
fn param_shape_ok(param: &str) -> bool {
    !param.is_empty()
        && param.len() <= 64
        && param
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '_' | '.' | '-'))
}

pub fn sanitise_dropped_params(params: &[String]) -> (Vec<String>, usize) {
    let mut kept = Vec::new();
    let mut dropped = 0usize;
    for param in params {
        if param_shape_ok(param) {
            kept.push(param.clone());
        } else {
            dropped += 1;
        }
    }
    (kept, dropped)
}

fn hex_encode(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Outcome of loading the capabilities file. Load never fails:
/// every anomaly degrades to an empty cache plus a warning,
/// except an unknown future `schema`, which additionally refuses
/// persist (`unknown_schema`).
#[derive(Clone, Debug)]
pub struct LoadedCapabilities {
    pub file: CapabilitiesFile,
    pub warning: Option<String>,
    pub unknown_schema: bool,
    pub dropped_rows: usize,
}

impl LoadedCapabilities {
    fn empty_with(warning: Option<String>) -> Self {
        Self {
            file: CapabilitiesFile::empty(),
            warning,
            unknown_schema: false,
            dropped_rows: 0,
        }
    }
}

/// Load `<state_dir>/llm-capabilities.json` fail-soft: missing,
/// symlinked, oversize, or corrupt ⇒ empty cache (with a warning
/// where the operator should know); unknown schema ⇒ empty plus
/// refuse-persist. Rows are validated individually; invalid rows
/// are dropped whole and counted.
pub fn load_capabilities(path: &Path) -> LoadedCapabilities {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(_) => return LoadedCapabilities::empty_with(None),
    };
    if metadata.file_type().is_symlink() {
        return LoadedCapabilities::empty_with(Some(
            "capabilities file is a symlink; treated as empty cache".to_string(),
        ));
    }
    if metadata.len() > MAX_CAPABILITIES_FILE_BYTES {
        return LoadedCapabilities::empty_with(Some(format!(
            "capabilities file exceeds {} bytes; treated as empty cache",
            MAX_CAPABILITIES_FILE_BYTES
        )));
    }
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) => {
            return LoadedCapabilities::empty_with(Some(format!(
                "capabilities file unreadable ({e}); treated as empty cache"
            )));
        }
    };
    let value: serde_json::Value = match serde_json::from_slice(&bytes) {
        Ok(value) => value,
        Err(_) => {
            return LoadedCapabilities::empty_with(Some(
                "capabilities file is corrupt; treated as empty cache".to_string(),
            ));
        }
    };
    let schema = value.get("schema").and_then(serde_json::Value::as_u64);
    match schema {
        Some(1) => {}
        Some(other) => {
            return LoadedCapabilities {
                file: CapabilitiesFile::empty(),
                warning: Some(format!(
                    "capabilities file schema {other} is newer than supported; \
                     cache ignored and persist refused"
                )),
                unknown_schema: true,
                dropped_rows: 0,
            };
        }
        None => {
            return LoadedCapabilities::empty_with(Some(
                "capabilities file has no schema version; treated as empty cache".to_string(),
            ));
        }
    }
    if let Some(ladder) = value
        .get("ladder_version")
        .and_then(serde_json::Value::as_u64)
    {
        if ladder != u64::from(LADDER_VERSION) {
            return LoadedCapabilities::empty_with(Some(format!(
                "capabilities file ladder_version {ladder} is stale; treated as empty cache"
            )));
        }
    }
    let mut file = CapabilitiesFile::empty();
    let mut dropped_rows = 0usize;
    if let Some(rows) = value.get("rows").and_then(serde_json::Value::as_object) {
        for (key, row_value) in rows {
            let key_ok = key.len() == 64
                && key
                    .chars()
                    .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase());
            let row = if key_ok {
                serde_json::from_value::<CapabilityRow>(row_value.clone()).ok()
            } else {
                None
            };
            match row {
                Some(row) if row.is_valid() => {
                    file.rows.insert(key.clone(), row);
                }
                _ => dropped_rows += 1,
            }
        }
    }
    LoadedCapabilities {
        file,
        warning: None,
        unknown_schema: false,
        dropped_rows,
    }
}

/// Persist the envelope via [`atomic_write_0600`] (temp born
/// 0600, `O_NOFOLLOW`, rename-over). Callers must refuse to call
/// this when the load reported `unknown_schema`.
pub fn save_capabilities(path: &Path, file: &CapabilitiesFile) -> CaduceusResult<()> {
    let data = serde_json::to_vec_pretty(file).map_err(CaduceusError::Json)?;
    atomic_write_0600(path, &data)
}

/// The snapshot/rollback procedure copies **only** these state-dir
/// file names — never the whole directory (a whole-dir copy would
/// sweep daemon-private env files into a snapshot).
pub const SNAPSHOT_COPY_FILE_NAMES: [&str; 3] = ["config.yaml", "state.db", "state.db-wal"];

/// Whether a state-dir entry name is in the snapshot exclude
/// classes: the capabilities cache (and its temps), assembled
/// worker env files, OCI run dirs, and capture artefacts. The
/// capabilities file is regenerable and must never be copied
/// into (or restored from) a snapshot.
pub fn is_snapshot_excluded_name(name: &str) -> bool {
    name.starts_with(CAPABILITIES_FILE_NAME)
        || (name.starts_with("caduceus_env_") && name.ends_with(".env"))
        || name == "oci-runs"
        || name == "capture"
}

/// Enumerate the snapshot copy set inside `state_dir`: entries
/// whose names are in [`SNAPSHOT_COPY_FILE_NAMES`], sorted. Every
/// other entry — including every excluded class above — is left
/// behind by construction.
pub fn snapshot_copy_entries(state_dir: &Path) -> CaduceusResult<Vec<PathBuf>> {
    let mut entries = Vec::new();
    let read_dir = fs::read_dir(state_dir).map_err(|e| {
        CaduceusError::Io(std::io::Error::new(
            e.kind(),
            format!("cannot list state dir {}: {e}", state_dir.display()),
        ))
    })?;
    for entry in read_dir {
        let entry = entry.map_err(CaduceusError::Io)?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if SNAPSHOT_COPY_FILE_NAMES.contains(&name.as_str()) {
            entries.push(entry.path());
        }
    }
    entries.sort();
    Ok(entries)
}
