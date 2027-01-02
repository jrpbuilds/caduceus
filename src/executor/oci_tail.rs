//! Host-side OCI binary tail: the
//! permanent `engine: oci` host path for the first-class
//! binary worker. The host serializes the prep input
//! envelope into the run's `/output` mount before dispatch
//! and, after the container exits, intakes the result
//! envelope as **untrusted input**.
//!
//! Intake invariants (enumerated):
//! - the result file is size-capped *before* parse
//!   ([`MAX_ENVELOPE_FILE_BYTES`], read via the shared
//!   `O_NOFOLLOW` capped reader) — an oversize envelope is
//!   never a host OOM;
//! - strict JSON: duplicate object keys reject (never
//!   last-wins into persist), deep nesting errors at the
//!   serde recursion limit, trailing garbage rejects;
//! - run binding: the envelope's `run_id` + `head_sha`
//!   must equal the dispatched run before anything
//!   persists — a delayed write from run A is never
//!   cross-attached to run B;
//! - the inner result must be schema v3 and pass the
//!   shipped v3 validator (same-binary tail; v1/v2
//!   migration would bless a downgrade);
//! - capture coherence: echo fields, finding accounting,
//!   usage alignment, pooled-spend recomputation, and
//!   field/cardinality bounds are enforced on the
//!   *deserialized* rows — the envelope path bypasses the
//!   in-process bounded constructors;
//! - capture text fields are re-scrubbed with the host
//!   secret before persist (the container runs with
//!   `secret: None` under the omit-and-disclose ruling,
//!   so producer-side scrubs must be re-applied host-side
//!   to restore `in_process` parity);
//! - a missing/partial/hostile envelope is a typed
//!   execution failure — never an empty-findings publish.
//!
//! Usage/token counts in the capture are container-
//! reported and therefore forgeable. Provenance is handled
//! by cross-check rather than labelling: lane splits must
//! concatenate to the whole-run usage, lane stats must
//! align 1:1, and the pooled finder spend must recompute
//! from the lane splits — calibration consumers must
//! still treat the figures as container-reported, never
//! as ground truth.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::executor::sandbox_spec::WORKER_LLM_API_KEY_ENV;
use crate::infra::config::Config;
use crate::infra::error::{CaduceusError, CaduceusResult};
use crate::infra::install::atomic_write_0600;
use crate::review::engine::capture::{
    CaptureMember, CapturePersist, CaptureRecord, CaptureRow, CAPTURE_DIR_NAME,
    CAPTURE_SCHEMA_VERSION,
};
use crate::review::engine::prep::PrepTimings;
use crate::review::engine::r#loop::{countable_tokens, LoopBudgets};
use crate::review::engine::synth::scrub_blob_field_capped;
pub use crate::review::engine::worker_run::{
    WorkerBudgetsWire, WorkerInputEnvelope, WorkerOutputEnvelope, WorkerVoiceWire,
};
use crate::review::gate::GateMode;
use crate::review::{
    validate_review_result, LaneFailureRecord, ReviewResult, TokenUsage, REVIEW_SCHEMA_VERSION,
};

/// Output-envelope schema version. The producer (`worker-
/// run`) stamps the inner result's v3 version onto
/// the outer envelope; the host tail accepts exactly that
/// version and rejects anything else as unsupported.
pub const ENVELOPE_SCHEMA_VERSION: u32 = REVIEW_SCHEMA_VERSION;

/// Result-envelope byte cap, enforced before parse
/// (precedent: the worker-result reader's bounded read).
/// The envelope carries a full result plus a full capture
/// record, so the cap sits above the 4 MiB result-only
/// cap; a legit envelope is far smaller.
pub const MAX_ENVELOPE_FILE_BYTES: u64 = 10 << 20;

/// Input-envelope file name inside the run output mount.
pub const PREP_INPUT_FILE_NAME: &str = "prep-input.json";

/// Container-side mirror mount path for the binary mode
/// (`CADUCEUS_REPO_PATH`).
pub const CONTAINER_MIRROR_PATH: &str = "/mirror";

// Capture cardinality caps: the byte cap alone does
// not bound row counts — a tiny-row bomb under the byte
// cap must still reject. Values sit well above producer
// maxima (dedupe keeps ≤100 clusters; lanes are a closed
// small set) so only hostile documents trip them.
pub const MAX_ENVELOPE_CLUSTERS: usize = 1024;
pub const MAX_ENVELOPE_DROPPED_ROWS: usize = 8192;
pub const MAX_ENVELOPE_FINDER_DROPS: usize = 8192;
pub const MAX_ENVELOPE_LANE_ROWS: usize = 256;
pub const MAX_ENVELOPE_RESPONSES_PER_LANE: usize = 100_000;
/// Synth usage rows retained by the producer: at most one
/// completed-call row (plus its `None` placeholder), empty
/// when synth never launched. The cap leaves generous
/// headroom for retained retry rows without reopening an
/// unbounded vec.
pub const MAX_ENVELOPE_SYNTH_RESPONSES: usize = 256;
pub const MAX_ENVELOPE_TRUNCATED_COUNT: u32 = 1_000_000;
pub const MAX_ENVELOPE_SUSPECT_DECODE_FAILURES: u32 = 1_000_000;

/// The binary-worker stanza signal: the operator declared
/// `sandbox.model` (the primary
/// signal), and the dedicated worker key is routed via
/// same-name `sandbox.pass_env` (the key leg: without it
/// `worker-run` cannot call the gateway). The harness
/// stanza declares neither a sandbox model nor the worker
/// key (it passes the LiteLLM hop key under its own name),
/// so the harness tail stays byte-identical.
pub fn binary_worker_mode(cfg: &Config) -> bool {
    cfg.sandbox.as_ref().is_some_and(|sb| {
        sb.model.is_some()
            && sb
                .pass_env
                .iter()
                .any(|name| name == WORKER_LLM_API_KEY_ENV)
    })
}

/// Whether a review run under `cfg` executes via the OCI binary
/// layer — the dispatch derivation in `daemon::tick::per_review`
/// factored to the one seam: the in-process engine arm wins
/// first, then the binary-worker stanza selects the first-class
/// OCI arm. In-process executions are not OCI executions.
/// Publication-time
/// provenance consumes this same derivation rather than a second
/// mode flag.
pub fn review_executed_via_oci(cfg: &Config) -> bool {
    cfg.review().map(|ar| ar.engine) != Some(crate::infra::config::ReviewEngine::InProcess)
        && binary_worker_mode(cfg)
}

/// The resolved engine kind for operator display (`doctor`).
///
/// Derivation lives here at the executor seam — the one
/// agreed home for engine selection: the single stored `oci` engine token
/// selects the OCI layer, binary-worker vs harness is
/// derived from the stanza signal in [`binary_worker_mode`],
/// and there is no distinct `oci_in_process` token anywhere
/// in config/doctor/spec surfaces. The in-process engine
/// wins first, mirroring [`review_executed_via_oci`].
///
/// One-agreed-pattern clarification: engine
/// derivation at the executor seam (this function, consumed
/// by tick dispatch, finalize provenance, the engine probe,
/// and doctor) and identity derivation at the auth
/// trait/provider (bot login) — one pattern
/// across layers, each layer deriving at its own seam,
/// never a second derivation path within a layer.
pub fn resolved_engine_kind(cfg: &Config) -> &'static str {
    if cfg.review().map(|ar| ar.engine) == Some(crate::infra::config::ReviewEngine::InProcess) {
        "in_process"
    } else if binary_worker_mode(cfg) {
        "oci (binary worker)"
    } else {
        "oci (harness)"
    }
}

/// Daemon-owned per-run output directory
/// (`<state_dir>/oci-runs/<run_id>/output`): the host tail
/// writes the prep input envelope here before dispatch;
/// the pre-flight probe preserves pre-existing contents
/// (`create_dir_all`), and the executor returns this same
/// directory's `worker-result.json` as the result path.
pub fn oci_run_output_dir(state_dir: &Path, run_id: &str) -> PathBuf {
    state_dir.join("oci-runs").join(run_id).join("output")
}

impl WorkerBudgetsWire {
    /// Wire form of the host-resolved engine budgets. The
    /// deadline span is measured from now so the worker's
    /// relaunch-anchored `Instant` approximates the host
    /// deadline (container-start offset is the disclosed
    /// F-d parity delta).
    pub fn from_loop_budgets(budgets: &LoopBudgets) -> Self {
        let deadline_secs = budgets.deadline.map(|deadline| {
            deadline
                .saturating_duration_since(std::time::Instant::now())
                .as_secs()
        });
        Self {
            max_rounds: budgets.max_rounds as u64,
            max_calls: budgets.max_calls as u64,
            max_tool_bytes: budgets.max_tool_bytes as u64,
            max_tokens: budgets.max_tokens,
            max_prompt_tokens: (budgets.max_prompt_tokens
                != crate::review::engine::finder::DEFAULT_MAX_PROMPT_TOKENS)
                .then_some(budgets.max_prompt_tokens),
            diet_retain_keys: budgets.diet_retain_keys as u64,
            diet_retain_bytes: (budgets.diet_retain_bytes
                != crate::review::engine::r#loop::diet_retain_bytes_for_keys(
                    budgets.diet_retain_keys,
                ))
            .then_some(budgets.diet_retain_bytes as u64),
            deadline_secs,
            review_token_ceiling: None,
            // USD posture is host-config, not a loop budget: the
            // dispatch site stamps it onto the wire (see
            // `per_review` OCI dispatch).
            usd_ceiling_micro: None,
            usd_rates: std::collections::BTreeMap::new(),
            usd_pricing_lookup: false,
            // Host-resolved at dispatch like the USD posture
            // (see the per_review OCI dispatch stamp).
            tool_batching: budgets.tool_batching,
            coverage_token_nudge: budgets.coverage_token_nudge,
            saturation_clean_exit_guard: budgets.saturation_clean_exit_guard,
            gate_mode: None,
        }
    }
}

/// Serialize and persist the prep input envelope into the
/// run output mount, symlink-safely: the directory itself
/// must not be a symlink, and the file is written via the
/// shared `atomic_write_0600` primitive (`create_new`
/// temp + rename at 0600), so a planted symlink at the
/// target name is replaced rather than followed — never a
/// host file-write primitive from container-writable
/// space. The directory is daemon-owned 0700 until the
/// container starts; the write happens before dispatch.
pub fn write_prep_input_envelope(
    output_dir: &Path,
    envelope: &WorkerInputEnvelope,
) -> CaduceusResult<PathBuf> {
    let metadata = std::fs::symlink_metadata(output_dir).map_err(|err| CaduceusError::Worker {
        context: "prep-input",
        stderr: format!(
            "cannot stat output dir {} for prep-input envelope: {err}",
            output_dir.display()
        ),
    })?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(CaduceusError::Worker {
            context: "prep-input",
            stderr: format!(
                "output dir {} is not a real directory; refusing prep-input write",
                output_dir.display()
            ),
        });
    }
    let canonical_dir = std::fs::canonicalize(output_dir).map_err(|err| CaduceusError::Worker {
        context: "prep-input",
        stderr: format!(
            "cannot resolve output dir {} for prep-input envelope: {err}",
            output_dir.display()
        ),
    })?;
    let body = serde_json::to_vec(envelope).map_err(|err| CaduceusError::Worker {
        context: "prep-input",
        stderr: format!("serialize prep-input envelope: {err}"),
    })?;
    let target = canonical_dir.join(PREP_INPUT_FILE_NAME);
    atomic_write_0600(&target, &body).map_err(|err| CaduceusError::Worker {
        context: "prep-input",
        stderr: format!("write {}: {err}", target.display()),
    })?;
    Ok(target)
}

/// The dispatched-run expectation every envelope is bound
/// to, plus the host egress secret re-applied to capture
/// text fields at intake.
#[derive(Clone, Copy, Debug)]
pub struct EnvelopeExpectation<'a> {
    pub run_id: &'a str,
    pub head_sha: &'a str,
    pub secret: Option<&'a str>,
}

/// A validated envelope, safe to persist/publish: the
/// capture has passed coherence checks and host re-scrub.
#[derive(Clone, Debug)]
pub struct ValidatedEnvelope {
    pub result: ReviewResult,
    pub capture: CaptureRecord,
}

fn envelope_worker_error(context: &'static str, stderr: String) -> CaduceusError {
    CaduceusError::Worker { context, stderr }
}

/// Strict JSON value: like `serde_json::Value` but the map
/// visitor rejects duplicate keys instead of last-wins, so
/// a hostile second `"result"` can never replace the value
/// that was validated.
enum StrictValue {
    Null,
    Bool(bool),
    Number(serde_json::Number),
    Text(String),
    Array(Vec<StrictValue>),
    Object(Vec<(String, StrictValue)>),
}

impl StrictValue {
    fn into_json_value(self) -> serde_json::Value {
        match self {
            StrictValue::Null => serde_json::Value::Null,
            StrictValue::Bool(value) => serde_json::Value::Bool(value),
            StrictValue::Number(value) => serde_json::Value::Number(value),
            StrictValue::Text(value) => serde_json::Value::String(value),
            StrictValue::Array(values) => {
                serde_json::Value::Array(values.into_iter().map(Self::into_json_value).collect())
            }
            StrictValue::Object(entries) => serde_json::Value::Object(
                entries
                    .into_iter()
                    .map(|(key, value)| (key, value.into_json_value()))
                    .collect(),
            ),
        }
    }
}

impl<'de> Deserialize<'de> for StrictValue {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct Visitor;
        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = StrictValue;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("any JSON value with unique object keys")
            }

            fn visit_bool<E: serde::de::Error>(self, value: bool) -> Result<Self::Value, E> {
                Ok(StrictValue::Bool(value))
            }

            fn visit_i64<E: serde::de::Error>(self, value: i64) -> Result<Self::Value, E> {
                Ok(StrictValue::Number(value.into()))
            }

            fn visit_u64<E: serde::de::Error>(self, value: u64) -> Result<Self::Value, E> {
                Ok(StrictValue::Number(value.into()))
            }

            fn visit_f64<E: serde::de::Error>(self, value: f64) -> Result<Self::Value, E> {
                let number = serde_json::Number::from_f64(value)
                    .ok_or_else(|| E::custom("non-finite JSON number"))?;
                Ok(StrictValue::Number(number))
            }

            fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<Self::Value, E> {
                Ok(StrictValue::Text(value.to_string()))
            }

            fn visit_string<E: serde::de::Error>(self, value: String) -> Result<Self::Value, E> {
                Ok(StrictValue::Text(value))
            }

            fn visit_none<E: serde::de::Error>(self) -> Result<Self::Value, E> {
                Ok(StrictValue::Null)
            }

            fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
                Ok(StrictValue::Null)
            }

            fn visit_some<D2>(self, deserializer: D2) -> Result<Self::Value, D2::Error>
            where
                D2: serde::Deserializer<'de>,
            {
                Deserialize::deserialize(deserializer)
            }

            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> Result<Self::Value, A::Error> {
                let mut values = Vec::new();
                while let Some(value) = seq.next_element()? {
                    values.push(value);
                }
                Ok(StrictValue::Array(values))
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> Result<Self::Value, A::Error> {
                let mut entries: Vec<(String, StrictValue)> = Vec::new();
                let mut seen: HashSet<String> = HashSet::new();
                while let Some((key, value)) = map.next_entry::<String, StrictValue>()? {
                    if !seen.insert(key.clone()) {
                        return Err(serde::de::Error::custom(format!(
                            "duplicate JSON object key {key:?}"
                        )));
                    }
                    entries.push((key, value));
                }
                Ok(StrictValue::Object(entries))
            }
        }
        deserializer.deserialize_any(Visitor)
    }
}

/// Intake the worker result envelope at *path* as
/// untrusted input and validate it against the dispatched
/// run. Every rejection is a typed execution failure
/// (`Worker` context, or `ReviewSchemaVersion` for a
/// version mismatch) — callers route it through the
/// retry budget exactly like a harness result failure,
/// and nothing persists on any rejection path.
pub fn parse_worker_output_envelope_file(
    path: &Path,
    expectation: &EnvelopeExpectation<'_>,
) -> CaduceusResult<ValidatedEnvelope> {
    // Size cap before parse, `O_NOFOLLOW` regular-file
    // read: a symlink, directory, FIFO, or oversize file
    // in the container-writable `/output` rejects here,
    // before allocation or parse.
    let bytes = crate::worker::worker_contract::read_capped_file(path, MAX_ENVELOPE_FILE_BYTES)
        .map_err(|err| envelope_worker_error("read", format!("{}: {err}", path.display())))?;
    let text = std::str::from_utf8(&bytes).map_err(|_| {
        envelope_worker_error(
            "parse",
            format!("{}: envelope is not valid UTF-8", path.display()),
        )
    })?;
    let strict: StrictValue = serde_json::from_slice(text.as_bytes()).map_err(|err| {
        envelope_worker_error(
            "parse",
            format!("{}: malformed envelope JSON: {err}", path.display()),
        )
    })?;
    let value = strict.into_json_value();

    // Envelope version gate precedes all other work: a
    // future version is unsupported, never best-effort
    // parsed (typed, mirroring the result-schema path).
    match value
        .get("schema_version")
        .and_then(serde_json::Value::as_u64)
    {
        Some(version) if version == u64::from(ENVELOPE_SCHEMA_VERSION) => {}
        Some(version) => {
            return Err(CaduceusError::ReviewSchemaVersion {
                found: version.min(u64::from(u32::MAX)) as u32,
                supported: ENVELOPE_SCHEMA_VERSION,
            });
        }
        None => {
            return Err(envelope_worker_error(
                "validate",
                format!(
                    "{}: envelope schema_version missing or not an integer",
                    path.display()
                ),
            ));
        }
    }

    let envelope: WorkerOutputEnvelope = serde_json::from_value(value).map_err(|err| {
        envelope_worker_error(
            "validate",
            format!("{}: envelope shape: {err}", path.display()),
        )
    })?;

    // Capture schema-version gate BEFORE the typed parse
    // (a known failure shape): a future-schema capture must surface
    // the typed schema-version rejection, never an
    // arbitrary `deny_unknown_fields` shape error from
    // deserializing fields this binary does not know.
    // Mirrors the outer envelope gate above.
    match envelope
        .capture
        .get("capture_schema_version")
        .and_then(serde_json::Value::as_u64)
    {
        Some(version) if version == u64::from(CAPTURE_SCHEMA_VERSION) => {}
        Some(version) => {
            return Err(CaduceusError::ReviewSchemaVersion {
                found: version.min(u64::from(u32::MAX)) as u32,
                supported: CAPTURE_SCHEMA_VERSION,
            });
        }
        None => {
            return Err(envelope_worker_error(
                "validate",
                format!(
                    "{}: envelope capture_schema_version missing or not an integer",
                    path.display()
                ),
            ));
        }
    }

    // The producer's capture rides as a `Value` passthrough; the
    // host tail parses it into the typed record here so every row
    // is coherence-checked before persist. A capture that does not
    // deserialize is a shape rejection, exactly like a malformed
    // envelope field.
    let mut capture: CaptureRecord = serde_json::from_value(envelope.capture).map_err(|err| {
        envelope_worker_error(
            "validate",
            format!("{}: envelope capture shape: {err}", path.display()),
        )
    })?;

    // Run binding: both identities must equal the
    // dispatched run before persist/finalize.
    if envelope.run_id != expectation.run_id {
        return Err(envelope_worker_error(
            "validate",
            format!(
                "{}: envelope run_id {:?} does not match dispatched run {:?}; refusing cross-run attach",
                path.display(),
                envelope.run_id,
                expectation.run_id
            ),
        ));
    }
    if envelope.head_sha != expectation.head_sha {
        return Err(envelope_worker_error(
            "validate",
            format!(
                "{}: envelope head_sha {:?} does not match dispatched head {:?}; refusing cross-run attach",
                path.display(),
                envelope.head_sha,
                expectation.head_sha
            ),
        ));
    }
    // Capture identity: a stamped capture head_sha must
    // agree with the dispatched head too (the capture is
    // persisted joined to history by it). Empty means
    // unstamped (partial captures) and is allowed.
    if !capture.head_sha.is_empty() && capture.head_sha != expectation.head_sha {
        return Err(envelope_worker_error(
            "validate",
            format!(
                "{}: capture head_sha {:?} does not match dispatched head {:?}; refusing cross-run attach",
                path.display(),
                capture.head_sha,
                expectation.head_sha
            ),
        ));
    }

    // Inner result: v3 only on the binary tail (the
    // producer is this same binary), then the shipped v3
    // validator — presence, verdict consistency, caps,
    // path/line semantics, usage arithmetic.
    if envelope.result.schema_version != REVIEW_SCHEMA_VERSION {
        return Err(CaduceusError::ReviewSchemaVersion {
            found: envelope.result.schema_version,
            supported: REVIEW_SCHEMA_VERSION,
        });
    }
    validate_review_result(&envelope.result).map_err(|err| {
        envelope_worker_error(
            "validate",
            format!("{}: inner result: {err}", path.display()),
        )
    })?;

    validate_capture_coherence(&envelope.result, &capture)
        .map_err(|err| envelope_worker_error("validate", format!("{}: {err}", path.display())))?;

    scrub_capture_host_side(&mut capture, expectation.secret);
    let mut result = envelope.result;
    scrub_result_host_side(&mut result, expectation.secret);
    Ok(ValidatedEnvelope { result, capture })
}

/// Re-apply the producer-side scrubs host-side (the
/// container ran with `secret: None`): row titles, evidence
/// snippets, verifier rationales, finder-drop labels, and
/// lane-failure messages. Idempotent for already-clean values
/// (the lane-failure copy was coherence-checked against
/// the same transform).
fn scrub_capture_host_side(capture: &mut CaptureRecord, secret: Option<&str>) {
    for cluster in capture.clusters.iter_mut() {
        scrub_row_host_side(&mut cluster.representative, secret);
    }
    for row in capture.dropped.iter_mut() {
        scrub_row_host_side(row, secret);
    }
    for drop in capture.finder_drops.iter_mut() {
        drop.label = scrub_blob_field_capped(&drop.label, secret, 80);
        if let Some(path) = &drop.path {
            let scrubbed =
                scrub_blob_field_capped(path, secret, crate::review::MAX_FINDING_PATH_BYTES);
            drop.path = crate::review::path_rejection_reason(&scrubbed)
                .is_none()
                .then_some(scrubbed);
        }
    }
    for failure in capture.lane_failures.iter_mut() {
        failure.message = scrub_blob_field_capped(&failure.message, secret, 80);
    }
    if let Some(reason) = &capture.degraded_reason {
        let scrubbed =
            scrub_blob_field_capped(reason, secret, crate::review::MAX_DEGRADED_REASON_BYTES);
        capture.degraded_reason = Some(scrubbed);
    }
    if let Some(coverage) = capture.coverage.as_mut() {
        scrub_coverage_host_side(coverage, secret);
    }
}

/// Re-apply the producer-side scrubs to the published
/// result host-side (the tail scrubbed only
/// the capture, but the result is the artifact that
/// publishes). Field set mirrors the in-process producer
/// scrubs: synth summary (uncapped), finding evidence
/// snippets and verifier rationales, the degraded reason,
/// and lane-failure messages. Finding title/body/
/// remediation carry no producer value-scrub in-process
/// either (LLM prose behind the publish-path pattern
/// redactor), so they are not value-scrubbed here either.
fn scrub_result_host_side(result: &mut ReviewResult, secret: Option<&str>) {
    if let Some(review) = result.review.as_mut() {
        review.summary = scrub_blob_field_capped(&review.summary, secret, usize::MAX);
        for finding in review.findings.iter_mut() {
            for evidence in finding.evidence.iter_mut() {
                evidence.snippet = scrub_blob_field_capped(
                    &evidence.snippet,
                    secret,
                    crate::review::MAX_EVIDENCE_SNIPPET_BYTES,
                );
            }
            if let Some(verifier) = finding.verifier.as_mut() {
                verifier.rationale = scrub_blob_field_capped(
                    &verifier.rationale,
                    secret,
                    crate::review::MAX_RATIONALE_BYTES,
                );
            }
        }
    }
    if let Some(reason) = &result.meta.degraded_reason {
        let scrubbed =
            scrub_blob_field_capped(reason, secret, crate::review::MAX_DEGRADED_REASON_BYTES);
        result.meta.degraded_reason = Some(scrubbed);
    }
    for failure in result.meta.lane_failures.iter_mut() {
        failure.message = scrub_blob_field_capped(&failure.message, secret, 80);
    }
    if let Some(coverage) = result.meta.coverage.as_mut() {
        scrub_coverage_host_side(coverage, secret);
    }
}

fn scrub_coverage_host_side(coverage: &mut crate::review::CoverageMeta, secret: Option<&str>) {
    coverage.unseen_paths.retain_mut(|path| {
        *path = scrub_blob_field_capped(path, secret, crate::review::MAX_FINDING_PATH_BYTES);
        crate::review::path_rejection_reason(path).is_none()
            && !crate::review::engine::prep::is_secret_path(path)
    });
    if let Some(reason) = &coverage.partial_reason {
        coverage.partial_reason = Some(scrub_blob_field_capped(
            reason,
            secret,
            crate::review::MAX_COVERAGE_PARTIAL_REASON_BYTES,
        ));
    }
}

fn scrub_row_host_side(row: &mut CaptureRow, secret: Option<&str>) {
    row.title = scrub_blob_field_capped(&row.title, secret, crate::review::MAX_FINDING_TITLE_BYTES);
    if let Some(body) = &row.body {
        row.body = Some(scrub_blob_field_capped(
            body,
            secret,
            crate::review::MAX_FINDING_BODY_BYTES,
        ));
    }
    for evidence in row.evidence.iter_mut() {
        evidence.snippet = scrub_blob_field_capped(
            &evidence.snippet,
            secret,
            crate::review::MAX_EVIDENCE_SNIPPET_BYTES,
        );
    }
    if let Some(verifier) = row.verifier.as_mut() {
        verifier.rationale = scrub_blob_field_capped(
            &verifier.rationale,
            secret,
            crate::review::MAX_RATIONALE_BYTES,
        );
    }
}

/// Persist a validated capture through the fail-soft
/// store, with one guard the in-process path does not
/// need: a pre-existing capture file for the same
/// capture `run_id` with *different* bytes is never
/// silently overwritten (a replay of the identical
/// envelope is byte-identical and passes through the
/// store's atomic rewrite harmlessly).
#[allow(clippy::too_many_arguments)]
pub fn persist_envelope_capture(
    state_dir: &Path,
    capture: &CaptureRecord,
    review_run_id: &str,
    route_class: &str,
    prep_timings: Option<PrepTimings>,
    image_digest: Option<&str>,
    image_repo_digest: Option<&str>,
    image_pin_digest: Option<&str>,
    config_posture_sha256: Option<&str>,
    gate_signal: Option<&str>,
) -> CapturePersist {
    // Host-known echoes: `route_class` derives from the
    // host config (the container value, built from forwarded env,
    // may be empty or diverge — host wins when it has a value),
    // and prep timings were measured host-side where prep ran.
    // Container-stamped stage/lane timings stay worker-reported.
    // Minimal provenance: `image_digest` is the acquired
    // runtime-inspection id threaded from the executor; the
    // host stamps it when present (worker assembly leaves it
    // `None`). `worker_binary_sha256` is deliberately NOT
    // re-stamped here — the worker stamped its own exe at
    // assembly, and a daemon-side overwrite would misrecord
    // the binary in exactly the skew case provenance catches.
    let mut host_stamped = capture.clone();
    if !route_class.is_empty() {
        host_stamped.route_class = route_class.to_string();
    }
    if let Some(posture) = config_posture_sha256.filter(|value| !value.is_empty()) {
        host_stamped.config_posture_sha256 = posture.to_string();
    }
    // `gate_signal` is fill-if-absent, matching the never-relabel
    // provenance invariant of `worker_binary_sha256`: a worker-stamped
    // signal is the worker's own gate authority and must not be
    // silently overwritten by the host (version-skew is rejected at
    // intake, never relabeled at persist).
    if host_stamped.gate_signal.is_none() {
        if let Some(signal) = gate_signal.filter(|value| !value.is_empty()) {
            host_stamped.gate_signal = Some(signal.to_string());
        }
    }
    if let Some(digest) = image_digest.filter(|value| !value.is_empty()) {
        host_stamped.image_digest = Some(digest.to_string());
    }
    // Full provenance: repo/pin stamp present-wins like
    // `image_digest`; `execution_regime` is stamped
    // unconditionally — this seam only persists envelope
    // (OCI) captures, so it is the regime authority and
    // overwrites any envelope value. `worker_binary_sha256`
    // stays untouched (never-overwrite rule above).
    if let Some(repo) = image_repo_digest.filter(|value| !value.is_empty()) {
        host_stamped.image_repo_digest = Some(repo.to_string());
    }
    if let Some(pin) = image_pin_digest.filter(|value| !value.is_empty()) {
        host_stamped.image_pin_digest = Some(pin.to_string());
    }
    host_stamped.execution_regime = Some("oci_binary".to_string());
    if let Some(timings) = prep_timings {
        host_stamped.prep_ms = Some(timings.prep_ms);
        host_stamped.prep_listing_ms = Some(timings.prep_listing_ms);
        host_stamped.prep_fetch_ms = Some(timings.prep_fetch_ms);
    }
    let dir = state_dir.join(CAPTURE_DIR_NAME);
    let target = dir.join(format!("run-{}.json", capture.run_id));
    if let Ok(existing) = std::fs::read(&target) {
        let mut stamped = host_stamped.clone();
        stamped.review_run_id = review_run_id.to_string();
        if let Ok(candidate) = serde_json::to_vec(&stamped) {
            if existing != candidate {
                return CapturePersist::Skipped("capture_run_id_collision");
            }
        }
    }
    crate::review::engine::capture::persist_capture(state_dir, &host_stamped, review_run_id)
}

fn coherence_err(message: String) -> CaduceusError {
    CaduceusError::Config(format!("capture coherence: {message}"))
}

fn bound_len(field: &str, value: &str, max: usize) -> CaduceusResult<()> {
    if value.len() > max {
        return Err(coherence_err(format!(
            "{field} exceeds limit of {max} bytes (got {})",
            value.len()
        )));
    }
    Ok(())
}

fn required_bound_len(field: &str, value: &str, max: usize) -> CaduceusResult<()> {
    if value.is_empty() {
        return Err(coherence_err(format!("{field} must not be empty")));
    }
    bound_len(field, value, max)
}

fn confidence_bound(field: &str, value: u8) -> CaduceusResult<()> {
    if value > 100 {
        return Err(coherence_err(format!(
            "{field} confidence {value} exceeds 100"
        )));
    }
    Ok(())
}

fn path_bound(field: &str, path: &str) -> CaduceusResult<()> {
    bound_len(field, path, crate::review::MAX_FINDING_PATH_BYTES)?;
    if let Some(reason) = crate::review::path_rejection_reason(path) {
        return Err(coherence_err(format!("{field} path rejected: {reason}")));
    }
    Ok(())
}

fn row_bounds(row: &CaptureRow, scope: &str) -> CaduceusResult<()> {
    required_bound_len(
        &format!("{scope}.finding_id"),
        &row.finding_id,
        crate::review::MAX_FINDING_ID_BYTES,
    )?;
    required_bound_len(
        &format!("{scope}.source_finder"),
        &row.source_finder,
        crate::review::MAX_SOURCE_FINDER_BYTES,
    )?;
    required_bound_len(&format!("{scope}.category"), &row.category, 64)?;
    required_bound_len(
        &format!("{scope}.title"),
        &row.title,
        crate::review::MAX_FINDING_TITLE_BYTES,
    )?;
    if let Some(body) = &row.body {
        bound_len(
            &format!("{scope}.body"),
            body,
            crate::review::MAX_FINDING_BODY_BYTES,
        )?;
    }
    if let Some(path) = &row.path {
        path_bound(&format!("{scope}.path"), path)?;
    }
    if let Some(symbol) = &row.symbol {
        bound_len(
            &format!("{scope}.symbol"),
            symbol,
            crate::review::MAX_SYMBOL_BYTES,
        )?;
    }
    match (row.line, row.line_end) {
        (Some(0), _) | (_, Some(0)) => {
            return Err(coherence_err(format!("{scope}.line must be 1-based")));
        }
        (Some(line), Some(line_end)) if line_end < line => {
            return Err(coherence_err(format!(
                "{scope}.line_end {line_end} precedes line {line}"
            )));
        }
        (None, Some(_)) => {
            return Err(coherence_err(format!("{scope}.line_end requires line")));
        }
        _ => {}
    }
    confidence_bound(&format!("{scope}.finder_confidence"), row.finder_confidence)?;
    if let Some(value) = row.persisted_confidence {
        confidence_bound(&format!("{scope}.persisted_confidence"), value)?;
    }
    if let Some(value) = row.final_confidence {
        confidence_bound(&format!("{scope}.final_confidence"), value)?;
    }
    if row.evidence.len() > crate::review::MAX_EVIDENCE_ITEMS {
        return Err(coherence_err(format!(
            "{scope}.evidence exceeds limit of {} items (got {})",
            crate::review::MAX_EVIDENCE_ITEMS,
            row.evidence.len()
        )));
    }
    for (index, evidence) in row.evidence.iter().enumerate() {
        let scope = format!("{scope}.evidence[{index}]");
        path_bound(&scope, &evidence.path)?;
        if evidence.line_start == 0 || evidence.line_end < evidence.line_start {
            return Err(coherence_err(format!(
                "{scope} span is invalid ({}..={})",
                evidence.line_start, evidence.line_end
            )));
        }
        bound_len(
            &format!("{scope}.snippet"),
            &evidence.snippet,
            crate::review::MAX_EVIDENCE_SNIPPET_BYTES,
        )?;
    }
    if row.union_n > crate::review::MAX_EVIDENCE_ITEMS {
        return Err(coherence_err(format!(
            "{scope}.union_n {} exceeds the evidence cap",
            row.union_n
        )));
    }
    if row.gate_action != "persist" && row.gate_action != "drop" {
        return Err(coherence_err(format!(
            "{scope}.gate_action {:?} is not persist|drop",
            row.gate_action
        )));
    }
    required_bound_len(&format!("{scope}.gate_reason"), &row.gate_reason, 64)?;
    if let Some(reason) = &row.gate_secondary_reason {
        bound_len(&format!("{scope}.gate_secondary_reason"), reason, 64)?;
    }
    if let Some(error) = &row.verifier_error {
        bound_len(&format!("{scope}.verifier_error"), error, 64)?;
    }
    if let Some(effort) = &row.verifier_effort {
        if !matches!(effort.as_str(), "none" | "low" | "medium" | "high") {
            return Err(coherence_err(format!(
                "{scope}.verifier_effort {effort:?} is not a known effort wire name"
            )));
        }
    }
    if let Some(model) = &row.verifier_model_reported {
        bound_len(
            &format!("{scope}.verifier_model_reported"),
            model,
            crate::review::MAX_MODEL_NAME_BYTES,
        )?;
    }
    if let Some(verifier) = &row.verifier {
        confidence_bound(&format!("{scope}.verifier.confidence"), verifier.confidence)?;
        bound_len(
            &format!("{scope}.verifier.rationale"),
            &verifier.rationale,
            crate::review::MAX_RATIONALE_BYTES,
        )?;
    }
    if row.absorbed_members.len() > MAX_ENVELOPE_CLUSTERS {
        return Err(coherence_err(format!(
            "{scope}.absorbed_members exceed the cardinality cap"
        )));
    }
    for (member_index, member) in row.absorbed_members.iter().enumerate() {
        member_bounds(member, &format!("{scope}.absorbed_members[{member_index}]"))?;
    }
    Ok(())
}

fn member_bounds(member: &CaptureMember, scope: &str) -> CaduceusResult<()> {
    required_bound_len(
        &format!("{scope}.finding_id"),
        &member.finding_id,
        crate::review::MAX_FINDING_ID_BYTES,
    )?;
    required_bound_len(
        &format!("{scope}.source_finder"),
        &member.source_finder,
        crate::review::MAX_SOURCE_FINDER_BYTES,
    )?;
    required_bound_len(&format!("{scope}.category"), &member.category, 64)?;
    confidence_bound(&format!("{scope}.confidence"), member.confidence)?;
    tier_bound(&format!("{scope}.static_tier"), &member.static_tier)?;
    Ok(())
}

fn tier_bound(field: &str, tier: &Option<String>) -> CaduceusResult<()> {
    if let Some(tier) = tier {
        if tier != "A" && tier != "B" {
            return Err(coherence_err(format!(
                "{field} static tier {tier:?} is not A|B"
            )));
        }
    }
    Ok(())
}

/// ULID shape check for the capture file stem: exactly
/// the 26-char Crockford alphabet the engine mints
/// (`Ulid::generate`), so a hostile `run_id` can never
/// become a path component (`../`, separators, NUL).
fn capture_run_id_shape_ok(run_id: &str) -> bool {
    const ULID_ALPHABET: &[u8] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
    run_id.len() == 26 && run_id.bytes().all(|byte| ULID_ALPHABET.contains(&byte))
}

/// `sha256:<64 hex>` shape (full provenance): the digest
/// half compares case-insensitively at selection time,
/// so the shape admits either hex case.
fn sha256_digest_shape(value: &str) -> bool {
    value.len() == 71
        && value.is_ascii()
        && value[..7].eq_ignore_ascii_case("sha256:")
        && value[7..].bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// Version-skew guard at OCI intake: a worker-stamped gate signal
/// that disagrees with the host's resolved gate mode means the
/// worker ran a different regime (e.g. a pre-mode worker applying
/// the old banded gate while the host resolves severity_verdict).
/// Reject the envelope rather than persisting a mislabeled capture.
/// Absent stamps are tolerated for pre-stamp workers. Errors are
/// `CaduceusError::Worker` (like every envelope-validate failure)
/// so the LLM circuit breaker stays untouched and retry consumes
/// the worker budget.
pub fn check_gate_signal_skew(
    capture: &CaptureRecord,
    meta: &crate::review::RunMeta,
    host_gate_mode: &str,
) -> CaduceusResult<()> {
    if let Some(sig) = capture.gate_signal.as_deref() {
        if sig != host_gate_mode {
            return Err(envelope_worker_error(
                "validate",
                format!("capture.gate_signal {sig:?} != host gate_mode {host_gate_mode:?}"),
            ));
        }
    }
    if let Some(mode) = meta.gate_mode.as_deref() {
        if mode != host_gate_mode {
            return Err(envelope_worker_error(
                "validate",
                format!("meta.gate_mode {mode:?} != host gate_mode {host_gate_mode:?}"),
            ));
        }
    }
    Ok(())
}

/// Full capture-coherence validation of a *deserialized*
/// container capture against its result. Re-derives every
/// producer invariant the envelope path would otherwise
/// bypass: schema stamp, meta echoes (including the
/// lane-failure copy under the producer's scrub transform),
/// finding accounting, usage alignment, pooled-spend
/// attribution, and per-row bounds.
pub fn validate_capture_coherence(
    result: &ReviewResult,
    capture: &CaptureRecord,
) -> CaduceusResult<()> {
    let meta = &result.meta;

    if capture.capture_schema_version != CAPTURE_SCHEMA_VERSION {
        return Err(coherence_err(format!(
            "capture_schema_version {} is not the current {CAPTURE_SCHEMA_VERSION}",
            capture.capture_schema_version
        )));
    }
    if !capture_run_id_shape_ok(&capture.run_id) {
        return Err(coherence_err(format!(
            "capture run_id {:?} is not a single-component ULID",
            capture.run_id
        )));
    }
    if !capture.review_run_id.is_empty() {
        return Err(coherence_err(
            "capture review_run_id must be empty pre-persist (the host stamps it at the store seam)"
                .to_string(),
        ));
    }
    if capture.engine_version != meta.engine_version {
        return Err(coherence_err(format!(
            "engine_version echo {:?} != result meta {:?}",
            capture.engine_version, meta.engine_version
        )));
    }
    if capture.rubric_version != meta.rubric_version {
        return Err(coherence_err(format!(
            "rubric_version echo {:?} != result meta {:?}",
            capture.rubric_version, meta.rubric_version
        )));
    }
    if capture.gate_ran != meta.gate_ran {
        return Err(coherence_err(format!(
            "gate_ran echo {} != result meta {}",
            capture.gate_ran, meta.gate_ran
        )));
    }
    if capture.degraded_reason != meta.degraded_reason {
        return Err(coherence_err(
            "degraded_reason echo != result meta degraded_reason".to_string(),
        ));
    }
    if capture.coverage != meta.coverage {
        return Err(coherence_err(
            "coverage echo != result meta coverage".to_string(),
        ));
    }
    if capture.started_at != meta.started_at || capture.finished_at != meta.finished_at {
        return Err(coherence_err(
            "started_at/finished_at echo != result meta timestamps".to_string(),
        ));
    }
    if let (Some(started), Some(finished)) = (capture.started_at, capture.finished_at) {
        if finished < started {
            return Err(coherence_err(
                "capture finished_at precedes started_at".to_string(),
            ));
        }
    }

    // Lane-failure echo under the producer transform:
    // assembly copies the wire records verbatim except
    // the message, which it re-scrubs capped at 80 B. The
    // container producer ran with `secret: None`, so
    // the expected transform is the cap-only scrub; the
    // host secret is re-applied to BOTH copies after
    // coherence (`scrub_capture_host_side` /
    // `scrub_result_host_side`), never as an equality with
    // a secret-bearing expectation (a
    // secret in the message must intake scrubbed, not
    // reject as incoherent).
    let expected_failures: Vec<LaneFailureRecord> = meta
        .lane_failures
        .iter()
        .map(|record| LaneFailureRecord {
            message: scrub_blob_field_capped(&record.message, None, 80),
            ..record.clone()
        })
        .collect();
    if capture.lane_failures != expected_failures {
        return Err(coherence_err(
            "lane_failures echo differs from result meta lane_failures under the producer scrub transform"
                .to_string(),
        ));
    }
    for (index, failure) in capture.lane_failures.iter().enumerate() {
        required_bound_len(
            &format!("lane_failures[{index}].lane"),
            &failure.lane,
            crate::review::MAX_LANE_FAILURE_LANE_BYTES,
        )?;
        required_bound_len(
            &format!("lane_failures[{index}].class"),
            &failure.class,
            crate::review::MAX_LANE_FAILURE_CLASS_BYTES,
        )?;
        bound_len(
            &format!("lane_failures[{index}].message"),
            &failure.message,
            crate::review::MAX_LANE_FAILURE_MESSAGE_BYTES,
        )?;
    }

    // Cardinality caps.
    if capture.clusters.len() > MAX_ENVELOPE_CLUSTERS {
        return Err(coherence_err(format!(
            "clusters exceed limit of {MAX_ENVELOPE_CLUSTERS} (got {})",
            capture.clusters.len()
        )));
    }
    if capture.dropped.len() > MAX_ENVELOPE_DROPPED_ROWS {
        return Err(coherence_err(format!(
            "dropped rows exceed limit of {MAX_ENVELOPE_DROPPED_ROWS} (got {})",
            capture.dropped.len()
        )));
    }
    if capture.finder_drops.len() > MAX_ENVELOPE_FINDER_DROPS {
        return Err(coherence_err(format!(
            "finder drops exceed limit of {MAX_ENVELOPE_FINDER_DROPS} (got {})",
            capture.finder_drops.len()
        )));
    }
    if capture.finder_lane_usage_responses.len() > MAX_ENVELOPE_LANE_ROWS
        || capture.finder_lane_loop_stats.len() > MAX_ENVELOPE_LANE_ROWS
        || capture.lane_skips.len() > MAX_ENVELOPE_LANE_ROWS
    {
        return Err(coherence_err(
            "lane rows exceed the lane cardinality cap".to_string(),
        ));
    }
    if capture.truncated_clusters.count > MAX_ENVELOPE_TRUNCATED_COUNT {
        return Err(coherence_err(format!(
            "truncated_clusters.count {} exceeds the cardinality cap",
            capture.truncated_clusters.count
        )));
    }
    required_bound_len(
        "truncated_clusters.reason",
        &capture.truncated_clusters.reason,
        64,
    )?;
    if capture.suspect_decode_failures > MAX_ENVELOPE_SUSPECT_DECODE_FAILURES {
        return Err(coherence_err(format!(
            "suspect_decode_failures {} exceeds the cardinality cap",
            capture.suspect_decode_failures
        )));
    }
    if let Some(outcome) = &capture.synth_outcome {
        bound_len("synth_outcome", outcome, 128)?;
    }
    if let Some(lane) = &capture.dominant_finder_lane {
        bound_len(
            "dominant_finder_lane",
            lane,
            crate::review::MAX_LANE_FAILURE_LANE_BYTES,
        )?;
    }

    // Full provenance: provenance shapes are bounded
    // when present — a malformed repo/pin/regime value
    // in an envelope is an intake rejection, not a
    // persisted row. Assembly leaves all three absent;
    // present values are still shape-checked (the host
    // seam overwrites regime at persist regardless).
    if let Some(repo) = &capture.image_repo_digest {
        let shape_ok = repo
            .rsplit_once('@')
            .map(|(repo_part, rest)| !repo_part.is_empty() && sha256_digest_shape(rest))
            .unwrap_or(false);
        if !shape_ok {
            return Err(coherence_err(format!(
                "image_repo_digest {repo:?} is not <repo>@sha256:<64 hex>"
            )));
        }
    }
    if let Some(pin) = &capture.image_pin_digest {
        if !sha256_digest_shape(pin) {
            return Err(coherence_err(format!(
                "image_pin_digest {pin:?} is not sha256:<64 hex>"
            )));
        }
    }
    if let Some(regime) = &capture.execution_regime {
        if regime != "in_process" && regime != "oci_binary" {
            return Err(coherence_err(format!(
                "execution_regime {regime:?} is outside the closed set"
            )));
        }
    }
    bound_len("repository", &capture.repository, 512)?;
    if !capture.config_posture_sha256.is_empty()
        && !(capture.config_posture_sha256.len() == 64
            && capture
                .config_posture_sha256
                .bytes()
                .all(|b| b.is_ascii_hexdigit()))
    {
        return Err(coherence_err(format!(
            "config_posture_sha256 {:?} must be empty or 64 ASCII hex chars",
            capture.config_posture_sha256
        )));
    }
    if let Some(signal) = &capture.gate_signal {
        required_bound_len("gate_signal", signal, 64)?;
        if GateMode::parse_wire(signal).is_none() {
            return Err(coherence_err(format!(
                "gate_signal {signal:?} is outside the closed set"
            )));
        }
    }
    if let Some(mode) = &meta.gate_mode {
        if GateMode::parse_wire(mode).is_none() {
            return Err(coherence_err(format!(
                "meta.gate_mode {mode:?} is outside the closed set"
            )));
        }
    }
    // The worker stamps both from one resolved mode; a divergence
    // is a forged envelope, never a stale one (absent is tolerated
    // for pre-mode workers).
    if let (Some(signal), Some(mode)) = (&capture.gate_signal, &meta.gate_mode) {
        if signal != mode {
            return Err(coherence_err(format!(
                "gate_signal {signal:?} != result meta gate_mode {mode:?}"
            )));
        }
    }

    // Per-row bounds + finding accounting: a finding_id may
    // repeat within one cluster (e.g. corroborating lanes
    // sharing a fingerprint), never across distinct persisted
    // or dropped clusters; every published finding must be a
    // persisted representative, and no dropped finding may
    // also be published.
    let mut cluster_owner: HashMap<String, usize> = HashMap::new();
    let mut persisted_reps: HashSet<String> = HashSet::new();
    fn account_rep(
        cluster_owner: &mut HashMap<String, usize>,
        finding_id: &str,
        slot: usize,
        scope: &str,
    ) -> CaduceusResult<()> {
        if cluster_owner.insert(finding_id.to_string(), slot).is_some() {
            return Err(coherence_err(format!(
                "{scope} finding_id {finding_id:?} is accounted for in more than one cluster"
            )));
        }
        Ok(())
    }
    fn account_member(
        cluster_owner: &mut HashMap<String, usize>,
        finding_id: &str,
        slot: usize,
        scope: &str,
    ) -> CaduceusResult<()> {
        match cluster_owner.get(finding_id) {
            Some(&owner) if owner == slot => Ok(()),
            Some(_) => Err(coherence_err(format!(
                "{scope} finding_id {finding_id:?} is accounted for in more than one cluster"
            ))),
            None => {
                cluster_owner.insert(finding_id.to_string(), slot);
                Ok(())
            }
        }
    }
    for (index, cluster) in capture.clusters.iter().enumerate() {
        let scope = format!("clusters[{index}]");
        let slot = index;
        row_bounds(&cluster.representative, &format!("{scope}.representative"))?;
        if !cluster.representative.absorbed_members.is_empty() {
            return Err(coherence_err(format!(
                "{scope}.representative.absorbed_members must be empty on persisted clusters"
            )));
        }
        account_rep(
            &mut cluster_owner,
            &cluster.representative.finding_id,
            slot,
            &scope,
        )?;
        persisted_reps.insert(cluster.representative.finding_id.clone());
        tier_bound(&format!("{scope}.static_tier"), &cluster.static_tier)?;
        if cluster.evidence_union_n > crate::review::MAX_EVIDENCE_ITEMS {
            return Err(coherence_err(format!(
                "{scope}.evidence_union_n {} exceeds the evidence cap",
                cluster.evidence_union_n
            )));
        }
        if cluster.members.len() > MAX_ENVELOPE_CLUSTERS {
            return Err(coherence_err(format!(
                "{scope}.members exceed the cardinality cap"
            )));
        }
        for (member_index, member) in cluster.members.iter().enumerate() {
            let member_scope = format!("{scope}.members[{member_index}]");
            member_bounds(member, &member_scope)?;
            account_member(&mut cluster_owner, &member.finding_id, slot, &member_scope)?;
        }
    }
    let mut dropped_ids: HashSet<String> = HashSet::new();
    for (index, row) in capture.dropped.iter().enumerate() {
        let scope = format!("dropped[{index}]");
        let slot = capture.clusters.len() + index;
        row_bounds(row, &scope)?;
        account_rep(&mut cluster_owner, &row.finding_id, slot, &scope)?;
        dropped_ids.insert(row.finding_id.clone());
        for (member_index, member) in row.absorbed_members.iter().enumerate() {
            account_member(
                &mut cluster_owner,
                &member.finding_id,
                slot,
                &format!("{scope}.absorbed_members[{member_index}]"),
            )?;
            dropped_ids.insert(member.finding_id.clone());
        }
    }
    let result_finding_ids: Vec<&str> = result
        .review
        .as_ref()
        .map(|review| {
            review
                .findings
                .iter()
                .map(|finding| finding.id.as_str())
                .collect()
        })
        .unwrap_or_default();
    for finding_id in &result_finding_ids {
        if dropped_ids.contains(*finding_id) {
            return Err(coherence_err(format!(
                "published finding {finding_id:?} also appears in dropped rows"
            )));
        }
        if !persisted_reps.contains(*finding_id) {
            return Err(coherence_err(format!(
                "published finding {finding_id:?} is absent from capture accounting"
            )));
        }
    }

    for (index, drop) in capture.finder_drops.iter().enumerate() {
        let scope = format!("finder_drops[{index}]");
        required_bound_len(&format!("{scope}.reason"), &drop.reason, 64)?;
        bound_len(&format!("{scope}.label"), &drop.label, 80)?;
        if let Some(source_finder) = &drop.source_finder {
            required_bound_len(
                &format!("{scope}.source_finder"),
                source_finder,
                crate::review::MAX_SOURCE_FINDER_BYTES,
            )?;
        }
        if let Some(category) = &drop.category {
            required_bound_len(&format!("{scope}.category"), category, 64)?;
        }
        if let Some(confidence) = drop.confidence {
            confidence_bound(&format!("{scope}.confidence"), confidence)?;
        }
        if let Some(path) = &drop.path {
            path_bound(&format!("{scope}.path"), path)?;
        }
        if let Some(line) = drop.line {
            if line == 0 {
                return Err(coherence_err(format!("{scope}.line must be 1-based")));
            }
        }
        if let Some(count) = drop.count {
            if count == 0 || count > u64::from(MAX_ENVELOPE_TRUNCATED_COUNT) {
                return Err(coherence_err(format!(
                    "{scope}.count {count} must be in 1..={MAX_ENVELOPE_TRUNCATED_COUNT}"
                )));
            }
        }
    }
    for (index, skip) in capture.lane_skips.iter().enumerate() {
        required_bound_len(
            &format!("lane_skips[{index}].lane"),
            &skip.lane,
            crate::review::MAX_LANE_FAILURE_LANE_BYTES,
        )?;
        required_bound_len(&format!("lane_skips[{index}].reason"), &skip.reason, 64)?;
    }

    // Usage alignment + pooled-spend cross-check (the
    // provenance substitute): lane splits concatenate to
    // the whole-run finder usage, stats align 1:1 in lane
    // order, and pooled/dominant/per-lane finder tokens
    // recompute from the splits exactly as the producer's
    // attribution derives them.
    // Per-lane caps BEFORE the concatenation clone: a
    // tiny-row envelope under the 10 MiB byte cap must
    // reject on cardinality without first cloning every
    // response (a second known failure shape).
    for (index, lane_usage) in capture.finder_lane_usage_responses.iter().enumerate() {
        if lane_usage.usage_responses.len() > MAX_ENVELOPE_RESPONSES_PER_LANE {
            return Err(coherence_err(format!(
                "finder_lane_usage_responses[{index}].usage_responses exceed the per-lane cap"
            )));
        }
    }
    let concatenated: Vec<Option<TokenUsage>> = capture
        .finder_lane_usage_responses
        .iter()
        .flat_map(|lane| lane.usage_responses.iter().cloned())
        .collect();
    if concatenated != capture.finder_usage_responses {
        return Err(coherence_err(
            "finder_lane_usage_responses concatenation != finder_usage_responses".to_string(),
        ));
    }
    if capture.finder_lane_loop_stats.len() != capture.finder_lane_usage_responses.len() {
        return Err(coherence_err(format!(
            "finder_lane_loop_stats {} rows != finder_lane_usage_responses {} rows",
            capture.finder_lane_loop_stats.len(),
            capture.finder_lane_usage_responses.len()
        )));
    }
    let mut lane_tokens: BTreeMap<&str, u64> = BTreeMap::new();
    let mut pooled: u64 = 0;
    let mut dominant: Option<(String, u64)> = None;
    for (index, lane_usage) in capture.finder_lane_usage_responses.iter().enumerate() {
        let scope = format!("finder_lane_usage_responses[{index}]");
        required_bound_len(
            &format!("{scope}.lane"),
            &lane_usage.lane,
            crate::review::MAX_LANE_FAILURE_LANE_BYTES,
        )?;
        bound_len(
            &format!("{scope}.model_used"),
            &lane_usage.model_used,
            crate::review::MAX_MODEL_NAME_BYTES,
        )?;
        if lane_usage.usage_responses.len() > MAX_ENVELOPE_RESPONSES_PER_LANE {
            return Err(coherence_err(format!(
                "{scope}.usage_responses exceed the per-lane cap"
            )));
        }
        let stats = &capture.finder_lane_loop_stats[index];
        if stats.lane != lane_usage.lane {
            return Err(coherence_err(format!(
                "finder_lane_loop_stats[{index}].lane {:?} != lane usage lane {:?}",
                stats.lane, lane_usage.lane
            )));
        }
        let tokens: u64 = lane_usage
            .usage_responses
            .iter()
            .filter_map(|usage| usage.as_ref())
            .map(countable_tokens)
            .fold(0u64, u64::saturating_add);
        if lane_tokens
            .insert(lane_usage.lane.as_str(), tokens)
            .is_some()
        {
            return Err(coherence_err(format!(
                "duplicate lane {:?} in finder_lane_usage_responses",
                lane_usage.lane
            )));
        }
        pooled = pooled.saturating_add(tokens);
        let beats = match &dominant {
            None => true,
            Some((_, best)) => tokens > *best,
        };
        if tokens > 0 && beats {
            dominant = Some((lane_usage.lane.clone(), tokens));
        }
    }
    for (index, stats) in capture.finder_lane_loop_stats.iter().enumerate() {
        let expected = lane_tokens.get(stats.lane.as_str()).copied().unwrap_or(0);
        if stats.finder_tokens != expected {
            return Err(coherence_err(format!(
                "finder_lane_loop_stats[{index}].finder_tokens {} != recomputed {expected} from lane splits",
                stats.finder_tokens
            )));
        }
    }
    if capture.pooled_finder_tokens != pooled {
        return Err(coherence_err(format!(
            "pooled_finder_tokens {} != recomputed {pooled} from lane splits",
            capture.pooled_finder_tokens
        )));
    }
    if capture.dominant_finder_lane != dominant.map(|(lane, _)| lane) {
        return Err(coherence_err(
            "dominant_finder_lane != recomputed argmax lane from lane splits".to_string(),
        ));
    }

    // Verifier/synth usage cardinality caps, mirroring the
    // finder per-lane cap: rows are tiny, so the envelope
    // byte cap alone does not bound their count.
    if capture.verifier_usage_responses.len() > MAX_ENVELOPE_RESPONSES_PER_LANE {
        return Err(coherence_err(format!(
            "verifier_usage_responses {} exceed the per-lane cap",
            capture.verifier_usage_responses.len()
        )));
    }
    if capture.synth_usage_responses.len() > MAX_ENVELOPE_SYNTH_RESPONSES {
        return Err(coherence_err(format!(
            "synth_usage_responses {} exceed the synth cap",
            capture.synth_usage_responses.len()
        )));
    }

    // Pooled judged USD cross-checks. The computed/estimated
    // splits are priced from operator rate cards that do not
    // ride the envelope, so they cannot be recomputed
    // host-side; what recomputes exactly is the
    // upstream-reported rung (judged at the row's own
    // `upstream_micro_usd`, rates never consulted) and the
    // producer identities tying the totals together.
    let meta = &result.meta;
    let upstream_sum: u64 = capture
        .finder_usage_responses
        .iter()
        .chain(capture.verifier_usage_responses.iter())
        .chain(capture.synth_usage_responses.iter())
        .filter_map(|usage| usage.as_ref())
        .filter_map(|usage| usage.upstream_micro_usd)
        .fold(0u64, u64::saturating_add);
    if upstream_sum != meta.usd_upstream_micro {
        return Err(coherence_err(format!(
            "meta.usd_upstream_micro {} != recomputed {upstream_sum} from retained usage rows",
            meta.usd_upstream_micro
        )));
    }
    let split_sum = meta
        .usd_upstream_micro
        .saturating_add(meta.usd_computed_micro)
        .saturating_add(meta.usd_estimated_micro);
    if split_sum != meta.usd_pooled_micro {
        return Err(coherence_err(format!(
            "meta.usd_pooled_micro {} != upstream+computed+estimated {split_sum}",
            meta.usd_pooled_micro
        )));
    }
    if capture.pooled_judged_micro_usd != meta.usd_pooled_micro {
        return Err(coherence_err(format!(
            "capture.pooled_judged_micro_usd {} != meta.usd_pooled_micro {}",
            capture.pooled_judged_micro_usd, meta.usd_pooled_micro
        )));
    }

    Ok(())
}
