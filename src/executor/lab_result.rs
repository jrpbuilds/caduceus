//! Versioned lab-result envelope (Phase 5 L4, #930; the H5b seam).
//!
//! `LabResult` is the only shape a lab run may return through the
//! validated envelope path. Invariants:
//!
//! * Raw phase output never persists: assembly scrubs stdout/stderr
//!   through the same blob-scrub lineage as capture rows
//!   ([`crate::review::engine::synth::scrub_blob_field_capped`]),
//!   then records sha256 + byte length over the *scrubbed* text.
//!   There is deliberately no raw-length field anywhere on the type.
//! * Provenance fields carry the H5a v16 meanings (#860 D1–D3):
//!   `image_digest` is the acquired runtime-inspection id,
//!   `image_repo_digest` the repository digest the pin verified
//!   against, `image_pin_digest` the `sha256:<manifest>` half of
//!   the configured ref, and `execution_regime` the closed set
//!   {`in_process`, `oci_binary`} stamped by the persist seam.
//!   Absence encodes `None`, never a guess.
//! * Malformed envelopes are rejected at intake
//!   ([`validate_lab_result`]) and never persisted.
//! * `phase_timings_ms` is named-key lab evidence only; it is never
//!   an input to any production gate (pinned test-side, §D6 style).
//!
//! Two-phase dispatch (L3, #929) fills this envelope later; L4
//! defines the intake side only and invents no dispatch shapes.

use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::executor::oci_tail::sha256_digest_shape;
use crate::infra::install::atomic_write_0600;
use crate::review::engine::synth::scrub_blob_field_capped;

/// Lab-row schema version. Lab rows carry their own version,
/// deliberately independent of `CAPTURE_SCHEMA_VERSION`, so lab
/// and capture bumps cannot collide (#930 dependency note).
/// Intake refuses any other version, exact-equality both
/// directions like the worker envelope.
pub const LAB_SCHEMA_VERSION: u32 = 1;

/// Lab-row directory under the daemon state dir, mirroring the
/// capture dir pattern (`run-<run_id>.json` files).
pub const LAB_DIR_NAME: &str = "lab";

/// Closed `exec_outcome` set for one lab phase. Unknown values are
/// intake rejections: extending the vocabulary is a schema bump,
/// never silent acceptance. `short_circuited` marks a phase that
/// did not run because an earlier phase failed (setup failure
/// short-circuits in call order, never partial silent success).
pub const EXEC_OUTCOMES: &[&str] = &[
    "completed",
    "failed",
    "timed_out",
    "killed_over_ceiling",
    "signaled",
    "short_circuited",
];

/// Closed `execution_regime` set (H5a D3 vocabulary, shared with
/// capture rows so cohorts join on one axis).
pub const EXECUTION_REGIMES: &[&str] = &["in_process", "oci_binary"];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LabPhase {
    Setup,
    Test,
    Repro,
}

/// Named per-stage walls for the *review engine* stages a lab run
/// drove. No free-form map: the key set is the type. `None` =
/// stage never entered or unmeasured. Never B3 evidence.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LabPhaseTimings {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prep_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finder_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verifier_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub synth_ms: Option<u64>,
}

/// One executed (or short-circuited) lab phase, digests only.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LabPhaseResult {
    pub phase: LabPhase,
    pub exec_outcome: String,
    /// Bridge exit code when the phase exited normally; `None`
    /// when signaled/timed-out/killed (SupervisorOutcome precedent).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exec_exit_code: Option<i32>,
    pub exec_duration_ms: u64,
    /// sha256 hex over the scrubbed stdout text.
    pub stdout_sha256: String,
    /// Byte length of the scrubbed stdout text. The raw length is
    /// never recorded anywhere.
    pub stdout_scrubbed_len: u64,
    pub stderr_sha256: String,
    pub stderr_scrubbed_len: u64,
}

/// The versioned lab envelope. Additive fields are serde-defaulted
/// so rows written before a later additive bump still decode;
/// `lab_schema_version` itself is exact-match at intake.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LabResult {
    pub lab_schema_version: u32,
    pub run_id: String,
    /// Lab profile slug echo (the L2 config key that admitted the run).
    pub repo: String,
    pub head_sha: String,
    /// Empty = unstamped (capture-row precedent).
    #[serde(default)]
    pub merge_base_sha: String,
    /// Per-phase rows in call order.
    #[serde(default)]
    pub phases: Vec<LabPhaseResult>,
    #[serde(default)]
    pub phase_timings_ms: LabPhaseTimings,
    /// Acquired image id (`NormalizedImage.id`) under OCI; `None`
    /// only under an in-process lab, never guessed from config.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_digest: Option<String>,
    /// Repository digest the configured pin verified against.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_repo_digest: Option<String>,
    /// `sha256:<manifest>` half of the configured image ref.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_pin_digest: Option<String>,
    /// Host-stamped at the persist seam; assembly passes through
    /// whatever the envelope facts carry and the seam overwrites
    /// it unconditionally (the seam is the regime authority).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution_regime: Option<String>,
}

/// Raw per-phase facts handed to assembly. This is the L4 intake
/// contract only; how a dispatcher (L3) produces these facts is
/// L3's design space. Raw output text lives here and nowhere else.
/// `Debug` is hand-written to redact the raw fields (lengths
/// only) so a stray `{:?}` can never leak pre-scrub text — which
/// exists precisely because it may carry secrets — into logs.
#[derive(Clone)]
pub struct LabPhaseFacts {
    pub phase: LabPhase,
    pub exec_outcome: String,
    pub exec_exit_code: Option<i32>,
    pub exec_duration_ms: u64,
    pub raw_stdout: String,
    pub raw_stderr: String,
}

impl fmt::Debug for LabPhaseFacts {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LabPhaseFacts")
            .field("phase", &self.phase)
            .field("exec_outcome", &self.exec_outcome)
            .field("exec_exit_code", &self.exec_exit_code)
            .field("exec_duration_ms", &self.exec_duration_ms)
            .field("raw_stdout_len", &self.raw_stdout.len())
            .field("raw_stderr_len", &self.raw_stderr.len())
            .finish()
    }
}

/// Envelope-level facts handed to assembly (provenance here is
/// assembly-supplied; the persist seam re-stamps authoritatively).
#[derive(Clone, Debug, Default)]
pub struct LabEnvelopeFacts {
    pub run_id: String,
    pub repo: String,
    pub head_sha: String,
    pub merge_base_sha: String,
    pub phase_timings_ms: LabPhaseTimings,
    pub image_digest: Option<String>,
    pub image_repo_digest: Option<String>,
    pub image_pin_digest: Option<String>,
    pub execution_regime: Option<String>,
}

/// Host-known provenance the persist seam stamps present-wins
/// (regime unconditionally), mirroring `persist_envelope_capture`.
#[derive(Clone, Debug, Default)]
pub struct LabProvenanceStamp {
    pub image_digest: Option<String>,
    pub image_repo_digest: Option<String>,
    pub image_pin_digest: Option<String>,
    pub execution_regime: String,
}

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}

fn is_bare_sha256_hex(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

/// Scrub one raw phase output and derive its persisted echo.
/// The cap is `usize::MAX` (scrub only, never truncate lab
/// output: truncation would silently change the digest domain);
/// size bounding of raw lab output is the dispatcher's concern.
fn scrub_and_digest(raw: &str, secret: Option<&str>) -> (String, u64) {
    let scrubbed = scrub_blob_field_capped(raw, secret, usize::MAX);
    let len = scrubbed.len() as u64;
    (sha256_hex(scrubbed.as_bytes()), len)
}

/// Assemble one persisted phase row from raw facts. Raw text is
/// scrubbed here and never reaches the returned value.
pub fn assemble_lab_phase(facts: &LabPhaseFacts, secret: Option<&str>) -> LabPhaseResult {
    let (stdout_sha256, stdout_scrubbed_len) = scrub_and_digest(&facts.raw_stdout, secret);
    let (stderr_sha256, stderr_scrubbed_len) = scrub_and_digest(&facts.raw_stderr, secret);
    LabPhaseResult {
        phase: facts.phase,
        exec_outcome: facts.exec_outcome.clone(),
        exec_exit_code: facts.exec_exit_code,
        exec_duration_ms: facts.exec_duration_ms,
        stdout_sha256,
        stdout_scrubbed_len,
        stderr_sha256,
        stderr_scrubbed_len,
    }
}

/// Assemble a full envelope from envelope facts + per-phase facts.
pub fn assemble_lab_result(
    envelope: LabEnvelopeFacts,
    phase_facts: Vec<LabPhaseFacts>,
    secret: Option<&str>,
) -> LabResult {
    LabResult {
        lab_schema_version: LAB_SCHEMA_VERSION,
        run_id: envelope.run_id,
        repo: envelope.repo,
        head_sha: envelope.head_sha,
        merge_base_sha: envelope.merge_base_sha,
        phases: phase_facts
            .iter()
            .map(|facts| assemble_lab_phase(facts, secret))
            .collect(),
        phase_timings_ms: envelope.phase_timings_ms,
        image_digest: envelope.image_digest,
        image_repo_digest: envelope.image_repo_digest,
        image_pin_digest: envelope.image_pin_digest,
        execution_regime: envelope.execution_regime,
    }
}

/// Intake validation: a malformed envelope is rejected here and
/// never persisted. Shape checks mirror `validate_capture_coherence`'s
/// H5a provenance block (present values bounded, closed sets closed).
pub fn validate_lab_result(result: &LabResult) -> Result<(), String> {
    if result.lab_schema_version != LAB_SCHEMA_VERSION {
        return Err(format!(
            "lab_schema_version {} is not the current {LAB_SCHEMA_VERSION}",
            result.lab_schema_version
        ));
    }
    // run_id becomes the file stem; keep it a plain identifier.
    if result.run_id.is_empty()
        || !result
            .run_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(format!(
            "run_id {:?} is not a plain identifier",
            result.run_id
        ));
    }
    if result.phases.is_empty() {
        return Err("lab result has no phases".to_string());
    }
    for row in &result.phases {
        if !EXEC_OUTCOMES.contains(&row.exec_outcome.as_str()) {
            return Err(format!(
                "exec_outcome {:?} is outside the closed set",
                row.exec_outcome
            ));
        }
        if !is_bare_sha256_hex(&row.stdout_sha256) {
            return Err(format!(
                "stdout_sha256 {:?} is not bare sha256 hex",
                row.stdout_sha256
            ));
        }
        if !is_bare_sha256_hex(&row.stderr_sha256) {
            return Err(format!(
                "stderr_sha256 {:?} is not bare sha256 hex",
                row.stderr_sha256
            ));
        }
    }
    if let Some(digest) = &result.image_digest {
        if !sha256_digest_shape(digest) {
            return Err(format!("image_digest {digest:?} is not sha256:<64 hex>"));
        }
    }
    if let Some(repo) = &result.image_repo_digest {
        let shape_ok = repo
            .rsplit_once('@')
            .map(|(repo_part, rest)| !repo_part.is_empty() && sha256_digest_shape(rest))
            .unwrap_or(false);
        if !shape_ok {
            return Err(format!(
                "image_repo_digest {repo:?} is not <repo>@sha256:<64 hex>"
            ));
        }
        // D2 checkability: when both halves are present, the pin
        // must be the suffix the repo digest verified against.
        if let Some(pin) = &result.image_pin_digest {
            let suffix = repo.rsplit_once('@').map(|(_, rest)| rest).unwrap_or("");
            if suffix != pin {
                return Err(format!(
                    "image_pin_digest {pin:?} does not match image_repo_digest suffix"
                ));
            }
        }
    }
    if let Some(pin) = &result.image_pin_digest {
        if !sha256_digest_shape(pin) {
            return Err(format!("image_pin_digest {pin:?} is not sha256:<64 hex>"));
        }
    }
    if let Some(regime) = &result.execution_regime {
        if !EXECUTION_REGIMES.contains(&regime.as_str()) {
            return Err(format!(
                "execution_regime {regime:?} is outside the closed set"
            ));
        }
    }
    Ok(())
}

/// Persist a lab result under `<state_dir>/lab/run-<run_id>.json`.
///
/// Host stamps apply present-wins (regime unconditionally: this
/// seam is the regime authority, D3) before validation, so stamped
/// values are shape-checked too. A malformed result — assembled
/// or stamped — is rejected and nothing is written. A pre-existing
/// file for the same `run_id` with different bytes is never
/// silently overwritten (envelope-persist precedent); a
/// byte-identical replay passes through the atomic rewrite. An
/// existing file that cannot be read fails closed (rejected,
/// never overwritten), and first creation is exclusive
/// (hard-link), so a concurrent persist for the same `run_id`
/// cannot silently win the check-then-write race.
pub fn persist_lab_result(
    state_dir: &Path,
    result: &LabResult,
    stamp: &LabProvenanceStamp,
) -> Result<PathBuf, String> {
    let mut stamped = result.clone();
    if let Some(digest) = stamp.image_digest.as_deref().filter(|v| !v.is_empty()) {
        stamped.image_digest = Some(digest.to_string());
    }
    if let Some(repo) = stamp.image_repo_digest.as_deref().filter(|v| !v.is_empty()) {
        stamped.image_repo_digest = Some(repo.to_string());
    }
    if let Some(pin) = stamp.image_pin_digest.as_deref().filter(|v| !v.is_empty()) {
        stamped.image_pin_digest = Some(pin.to_string());
    }
    stamped.execution_regime = Some(stamp.execution_regime.clone());

    validate_lab_result(&stamped)?;

    let dir = state_dir.join(LAB_DIR_NAME);
    fs::create_dir_all(&dir).map_err(|err| format!("create {}: {err}", dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o700));
    }
    let target = dir.join(format!("run-{}.json", stamped.run_id));
    let bytes = serde_json::to_vec_pretty(&stamped)
        .map_err(|err| format!("serialize lab result: {err}"))?;
    match fs::read(&target) {
        Ok(existing) => {
            if existing != bytes {
                return Err("lab_run_id_collision".to_string());
            }
            // Byte-identical replay: pass through the atomic rewrite.
            atomic_write_0600(&target, &bytes).map_err(|err| err.to_string())?;
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            create_lab_file_exclusive(&dir, &target, &stamped.run_id, &bytes)?;
        }
        Err(err) => {
            return Err(format!(
                "read existing lab result {}: {err}",
                target.display()
            ));
        }
    }
    Ok(target)
}

/// Create `target` exclusively with `bytes` at mode 0600 via a
/// fully-written same-directory temp hard-linked onto the target.
/// `link(2)` is atomic create-if-absent: a concurrent persist for
/// the same `run_id` that lands first turns this into a read-back
/// compare instead of a silent overwrite. Mirrors the
/// queue-identity claim pattern.
fn create_lab_file_exclusive(
    dir: &Path,
    target: &Path,
    run_id: &str,
    bytes: &[u8],
) -> Result<(), String> {
    use std::io::Write as _;

    let mut tmp_path = PathBuf::new();
    let mut file = None;
    for attempt in 0..8 {
        let candidate = dir.join(format!(
            ".run-{run_id}.json.tmp-{}-{attempt}",
            std::process::id()
        ));
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        match options.open(&candidate) {
            Ok(opened) => {
                tmp_path = candidate;
                file = Some(opened);
                break;
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => {
                return Err(format!(
                    "create temp lab result in {}: {err}",
                    dir.display()
                ));
            }
        }
    }
    let Some(mut file) = file else {
        return Err(format!(
            "create temp lab result in {}: name exhaustion",
            dir.display()
        ));
    };
    if let Err(err) = file.write_all(bytes).and_then(|()| file.sync_all()) {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!(
            "write temp lab result {}: {err}",
            tmp_path.display()
        ));
    }
    drop(file);
    match fs::hard_link(&tmp_path, target) {
        Ok(()) => {
            let _ = fs::remove_file(&tmp_path);
            Ok(())
        }
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
            let _ = fs::remove_file(&tmp_path);
            match fs::read(target) {
                Ok(existing) if existing == bytes => Ok(()),
                Ok(_) => Err("lab_run_id_collision".to_string()),
                Err(read_err) => Err(format!(
                    "read existing lab result {}: {read_err}",
                    target.display()
                )),
            }
        }
        Err(err) => {
            let _ = fs::remove_file(&tmp_path);
            Err(format!(
                "link lab result {} -> {}: {err}",
                tmp_path.display(),
                target.display()
            ))
        }
    }
}
