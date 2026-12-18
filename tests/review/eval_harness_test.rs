//! Eval Slice A deterministic core (tests-only; zero
//! `src/` diff): canonical cases encoding + hash-at-open
//! refusal (EA-1/S3/S6), synthetic-marker brand plumbing
//! (EA-4), XDG resolver canonicalize-before-check (EA-6/S5),
//! blind-sheet / adjudication / 15% mechanics (EA-5/EA-7/S4),
//! landed-capture consumption as a JSON value with
//! `span_read` present-but-ignored denominators (EA-3/S7,
//! K2/K3), strict 8-key prep loader (H1), predictions
//! artefact shape (H6), and shared-fake determinism +
//! zero-live-send evidence (EA-2/S1/S2, cells F1/F2).
//!
//! Encoding contract (S6, writer-named): canonical bytes
//! are compact JSON with object keys sorted bytewise, no
//! insignificant whitespace, strings emitted as UTF-8
//! (non-ASCII unescaped), integers in decimal, floats
//! refused, arrays in caller order except the cases index
//! which is sorted by `case_id`; exactly one trailing
//! `\n` on cases bytes. No wall-clock field, no platform
//! `Debug` rendering, no unordered map reaches a hash.

use caduceus::infra::error::CaduceusResult;
use caduceus::llm::client::ChatClient;
use caduceus::llm::types::{ChatMessage, ChatRequest, ChatResponse, ReasoningEffort, Role};
use caduceus::review::packs::RUBRIC_VERSION;
use fixtures::FakeClient;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::process::Command;

#[path = "../fixtures/mod.rs"]
mod fixtures;

use fixtures::{canonical_bytes, canonical_cases_bytes, sha256_hex, CanonError};

fn hash8(bytes: &[u8]) -> String {
    sha256_hex(bytes)[..8].to_string()
}

// ---------------------------------------------------------------- manifest

#[derive(Clone, Debug, PartialEq, Eq)]
struct CorpusManifest {
    schema_version: u32,
    rubric_version: u32,
    corpus_hash8: String,
    cases_sha256: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum OpenError {
    SchemaMismatch { manifest: u32 },
    RubricMismatch { manifest: u32, expected: u32 },
    HashMismatch { manifest: String, computed: String },
    MissingOrigin { case_id: String },
    Canonical(CanonError),
}

/// A corpus that passed open-time validation. Scoring entry
/// points take this type, so no score call can exist on a
/// refusal path (EA-1/S3/S5 validate-at-open).
#[derive(Clone, Debug, PartialEq)]
struct OpenedCorpus {
    manifest: CorpusManifest,
    cases: Vec<Value>,
}

fn origin_of(case: &Value) -> Option<&str> {
    case.get("origin").and_then(Value::as_str)
}

fn open_corpus(manifest: &CorpusManifest, cases: &[Value]) -> Result<OpenedCorpus, OpenError> {
    if manifest.schema_version != 1 {
        return Err(OpenError::SchemaMismatch {
            manifest: manifest.schema_version,
        });
    }
    if manifest.rubric_version != RUBRIC_VERSION {
        return Err(OpenError::RubricMismatch {
            manifest: manifest.rubric_version,
            expected: RUBRIC_VERSION,
        });
    }
    for case in cases {
        if !matches!(origin_of(case), Some("real") | Some("synthetic")) {
            return Err(OpenError::MissingOrigin {
                case_id: case
                    .get("case_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
            });
        }
    }
    let bytes = canonical_cases_bytes(cases).map_err(OpenError::Canonical)?;
    let computed_sha = sha256_hex(&bytes);
    if computed_sha != manifest.cases_sha256 {
        return Err(OpenError::HashMismatch {
            manifest: manifest.cases_sha256.clone(),
            computed: computed_sha,
        });
    }
    let computed8 = hash8(&bytes);
    if computed8 != manifest.corpus_hash8 {
        return Err(OpenError::HashMismatch {
            manifest: manifest.corpus_hash8.clone(),
            computed: computed8,
        });
    }
    Ok(OpenedCorpus {
        manifest: manifest.clone(),
        cases: cases.to_vec(),
    })
}

// ---------------------------------------------------------------- brand

/// Sealed sanitised-text brand. `SanitisedText` fields are
/// private to this module, so the only construction path
/// anywhere in this binary is [`brand::sanitise`] — a struct
/// literal minted from plain strings outside the module is a
/// compile error, not a runtime check. Cases that arrive as
/// JSON (corpus files) carry no brand; for those, the origin
/// check in `open_corpus` / `manifest_counts` is the refusal
/// point (missing or invalid origin refuses at open/count
/// time). Full sanitiser passes are Slice A follow-up scope;
/// the brand contract pinned here is marker carriage
/// sanitise -> assemble -> manifest.
mod brand {
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum Origin {
        Real,
        Synthetic,
    }

    impl Origin {
        pub fn wire(self) -> &'static str {
            match self {
                Origin::Real => "real",
                Origin::Synthetic => "synthetic",
            }
        }
    }

    pub struct SanitisedText {
        text: String,
        origin: Origin,
    }

    impl SanitisedText {
        pub fn text(&self) -> &str {
            &self.text
        }
        pub fn origin(&self) -> Origin {
            self.origin
        }
    }

    pub fn sanitise(raw: &str, origin: Origin) -> SanitisedText {
        SanitisedText {
            text: raw.to_string(),
            origin,
        }
    }
}

use brand::{sanitise, Origin, SanitisedText};

fn assemble_case(case_id: &str, brand: &SanitisedText) -> Value {
    json!({
        "case_id": case_id,
        "origin": brand.origin().wire(),
        "text": brand.text(),
    })
}

fn manifest_counts(cases: &[Value]) -> Result<(usize, usize), OpenError> {
    let mut real = 0;
    let mut synthetic = 0;
    for case in cases {
        match origin_of(case) {
            Some("real") => real += 1,
            Some("synthetic") => synthetic += 1,
            _ => {
                return Err(OpenError::MissingOrigin {
                    case_id: case
                        .get("case_id")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                });
            }
        }
    }
    Ok((real, synthetic))
}

fn shortfall_line(real: usize) -> Option<String> {
    if real < 30 {
        Some(format!(
            "shortfall vs 30 floor: real={real} synthetic-seed-only"
        ))
    } else {
        None
    }
}

// ---------------------------------------------------------------- resolver

#[derive(Clone, Debug, PartialEq, Eq)]
enum ResolveError {
    NoHome { searched: Vec<&'static str> },
    RepoTreeRefused { path: PathBuf },
}

/// Canonicalize the deepest existing ancestor and re-join
/// the remainder, so a symlinked parent is resolved before
/// the repo-tree check (S5 canonicalize-before-check).
fn canonicalize_ancestor(path: &Path) -> PathBuf {
    let mut existing = path;
    let mut rest: Vec<std::ffi::OsString> = Vec::new();
    loop {
        if existing.exists() {
            let mut out =
                std::fs::canonicalize(existing).unwrap_or_else(|_| existing.to_path_buf());
            for part in rest.iter().rev() {
                out.push(part);
            }
            return out;
        }
        match existing.parent() {
            Some(parent) => {
                if let Some(name) = existing.file_name() {
                    rest.push(name.to_os_string());
                }
                existing = parent;
            }
            None => return path.to_path_buf(),
        }
    }
}

fn resolve_eval_home(
    override_: Option<PathBuf>,
    xdg: Option<PathBuf>,
    home: Option<PathBuf>,
    repo_root: &Path,
) -> Result<PathBuf, ResolveError> {
    let candidate = match override_ {
        Some(p) => p,
        None => match xdg {
            Some(d) => d.join("caduceus").join("eval-corpus"),
            None => match home {
                Some(h) => h
                    .join(".local")
                    .join("share")
                    .join("caduceus")
                    .join("eval-corpus"),
                None => {
                    return Err(ResolveError::NoHome {
                        searched: vec!["CADUCEUS_EVAL_CORPUS", "XDG_DATA_HOME", "HOME"],
                    });
                }
            },
        },
    };
    let canonical = canonicalize_ancestor(&candidate);
    let repo = canonicalize_ancestor(repo_root);
    if canonical.starts_with(&repo) {
        return Err(ResolveError::RepoTreeRefused { path: canonical });
    }
    Ok(canonical)
}

fn resolve_from_env(repo_root: &Path) -> Result<PathBuf, ResolveError> {
    let override_ = std::env::var_os("CADUCEUS_EVAL_CORPUS").map(PathBuf::from);
    let xdg = std::env::var_os("XDG_DATA_HOME").map(PathBuf::from);
    let home = std::env::var_os("HOME").map(PathBuf::from);
    resolve_eval_home(override_, xdg, home, repo_root)
}

fn ensure_dir_0700(path: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

fn staging_dir(eval_home: &Path) -> PathBuf {
    eval_home.join("staging")
}

// ---------------------------------------------------------------- blind sheet

const BLIND_SHEET_KEYS: [&str; 6] = ["case_id", "path", "line", "symbol", "category", "title"];

#[derive(Clone, Debug, PartialEq, Eq)]
enum SheetError {
    UnknownKey(String),
    MissingCaseId,
}

fn blind_sheet(cases: &[Value]) -> Value {
    let mut sorted: Vec<Value> = cases.to_vec();
    sorted.sort_by(|a, b| {
        a.get("case_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .cmp(b.get("case_id").and_then(Value::as_str).unwrap_or(""))
    });
    let rows: Vec<Value> = sorted
        .iter()
        .map(|case| {
            let mut row = serde_json::Map::new();
            for key in BLIND_SHEET_KEYS {
                row.insert(
                    key.to_string(),
                    case.get(key).cloned().unwrap_or(Value::Null),
                );
            }
            Value::Object(row)
        })
        .collect();
    Value::Array(rows)
}

fn parse_blind_sheet(sheet: &Value) -> Result<(), SheetError> {
    let rows = sheet.as_array().ok_or(SheetError::MissingCaseId)?;
    for row in rows {
        let obj = row.as_object().ok_or(SheetError::MissingCaseId)?;
        if obj.get("case_id").and_then(Value::as_str).is_none() {
            return Err(SheetError::MissingCaseId);
        }
        for key in obj.keys() {
            if !BLIND_SHEET_KEYS.contains(&key.as_str()) {
                return Err(SheetError::UnknownKey(key.clone()));
            }
        }
    }
    Ok(())
}

// ---------------------------------------------------------------- adjudication

#[derive(Clone, Debug, PartialEq, Eq)]
enum AdjError {
    UnknownKey(String),
    TooManyRounds,
    RoundOutOfRange,
    MissingRounds,
}

fn parse_adjudication_record(record: &Value) -> Result<usize, AdjError> {
    let obj = record.as_object().ok_or(AdjError::MissingRounds)?;
    for key in obj.keys() {
        if !matches!(key.as_str(), "case_id" | "rounds") {
            return Err(AdjError::UnknownKey(key.clone()));
        }
    }
    let rounds = obj
        .get("rounds")
        .and_then(Value::as_array)
        .ok_or(AdjError::MissingRounds)?;
    if rounds.len() > 2 {
        return Err(AdjError::TooManyRounds);
    }
    for round in rounds {
        let robj = round.as_object().ok_or(AdjError::MissingRounds)?;
        for key in robj.keys() {
            if !matches!(key.as_str(), "round" | "role" | "outcome") {
                return Err(AdjError::UnknownKey(key.clone()));
            }
        }
        let n = robj.get("round").and_then(Value::as_u64).unwrap_or(0);
        if !(1..=2).contains(&n) {
            return Err(AdjError::RoundOutOfRange);
        }
    }
    Ok(rounds.len())
}

// ---------------------------------------------------------------- 15% gate

const UNCERTAIN_FREEZE_GATE_PCT: u32 = 15;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LabelState {
    Hand,
    Adjudicated,
    Uncertain,
    DisputedPending,
    WeakGithub,
    Legacy,
}

fn uncertain_counts(states: &[LabelState]) -> (usize, usize) {
    let numerator = states
        .iter()
        .filter(|s| **s == LabelState::Uncertain)
        .count();
    let denominator = states
        .iter()
        .filter(|s| {
            matches!(
                s,
                LabelState::Hand
                    | LabelState::Adjudicated
                    | LabelState::Uncertain
                    | LabelState::DisputedPending
            )
        })
        .count();
    (numerator, denominator)
}

fn freeze_permitted(states: &[LabelState]) -> bool {
    let (num, den) = uncertain_counts(states);
    // Exact boundary in integers: at the threshold passes,
    // above refuses. Never warn-and-freeze.
    (num as u32) * 100 <= UNCERTAIN_FREEZE_GATE_PCT * (den as u32)
}

// ---------------------------------------------------------------- provenance v2 (GT1 B2)

/// GT1 schema-v2 provenance block (converged spec §3.2): the
/// exact key set carried by every GT1 case's meta. Seed (schema
/// v1) cases carry no provenance and never pass through here.
const PROVENANCE_KEYS: [&str; 18] = [
    "source_kind",
    "repo",
    "source_refs",
    "reviewed_head_sha",
    "merge_base_sha",
    "merge_base_source",
    "base_branch",
    "fix_head_sha",
    "review_run_id",
    "capture_group_rule",
    "chosen_capture_id",
    "lag_days",
    "pr_text",
    "licence",
    "tuning_uses",
    "stage_b",
    "adjudicated_at",
    "dedup_note",
];

#[derive(Clone, Debug, PartialEq, Eq)]
enum ProvError {
    MissingProvenance { case_id: String },
    UnknownKey(String),
    MissingKey(&'static str),
    BadVocab { field: &'static str, value: String },
    BadSha { field: &'static str },
    BadField { field: &'static str },
    BadStageB,
    OriginProvenanceMismatch { case_id: String },
    SyntheticCapExceeded { synthetic: usize, total: usize },
    ManifestMismatch { field: &'static str },
}

fn case_id_of(case: &Value) -> String {
    case.get("case_id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string()
}

fn is_sha_like(s: &str) -> bool {
    (s.len() == 40 || s.len() == 64) && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Origin vocabulary here is the GT1 expected-finding `origin`
/// field (spec §3.1; B1 matcher `UnknownOrigin` boundary):
/// `real` | `synthetic-seeded`. That is a different layer from
/// the v1 seed corpus index vocab (`real` | `synthetic` in
/// `open_corpus` / `brand::Origin::wire`) — same words, different
/// fields; the crosswalk is pinned literally in the B2 tests so
/// neither helper can drift silently.
fn provenance_origin(source_kind: &str) -> Option<&'static str> {
    match source_kind {
        "gt2-escape" | "postmerge-fix" => Some("real"),
        "synthetic-seeded" => Some("synthetic-seeded"),
        _ => None,
    }
}

fn validate_provenance(case: &Value) -> Result<(), ProvError> {
    let case_id = case_id_of(case);
    let missing = || ProvError::MissingProvenance {
        case_id: case_id.clone(),
    };
    let prov = case.get("provenance").ok_or_else(missing)?;
    let obj = prov.as_object().ok_or_else(missing)?;
    for key in obj.keys() {
        if !PROVENANCE_KEYS.contains(&key.as_str()) {
            return Err(ProvError::UnknownKey(key.clone()));
        }
    }
    for key in PROVENANCE_KEYS {
        if !obj.contains_key(key) {
            return Err(ProvError::MissingKey(key));
        }
    }
    let vocab = |field: &'static str, allowed: &[&str]| -> Result<(), ProvError> {
        let value = obj[field].as_str().unwrap_or_default();
        if allowed.contains(&value) {
            Ok(())
        } else {
            Err(ProvError::BadVocab {
                field,
                value: value.to_string(),
            })
        }
    };
    vocab(
        "source_kind",
        &["gt2-escape", "postmerge-fix", "synthetic-seeded"],
    )?;
    vocab(
        "merge_base_source",
        &["merge-parents", "history", "reconstructed"],
    )?;
    vocab(
        "pr_text",
        &["at-review", "current-not-at-review", "edited-after-review"],
    )?;
    for field in ["reviewed_head_sha", "merge_base_sha", "fix_head_sha"] {
        match obj[field].as_str() {
            Some(s) if is_sha_like(s) => {}
            _ => return Err(ProvError::BadSha { field }),
        }
    }
    if obj["tuning_uses"].as_u64().is_none() {
        return Err(ProvError::BadField {
            field: "tuning_uses",
        });
    }
    if obj["lag_days"].as_i64().is_none_or(|n| n < 0) {
        return Err(ProvError::BadField { field: "lag_days" });
    }
    match &obj["review_run_id"] {
        Value::Null | Value::String(_) => {}
        _ => {
            return Err(ProvError::BadField {
                field: "review_run_id",
            });
        }
    }
    if obj["licence"].as_str().is_none_or(|s| s.is_empty()) {
        return Err(ProvError::BadField { field: "licence" });
    }
    // Stage B: exact keys, non-empty labeller list, and a
    // forced-choice confidence (the uncertain-bucket trigger).
    let stage_b = obj["stage_b"].as_object().ok_or(ProvError::BadStageB)?;
    if stage_b.len() != 2
        || !stage_b.contains_key("labellers")
        || !stage_b.contains_key("confidence")
    {
        return Err(ProvError::BadStageB);
    }
    let labellers = stage_b["labellers"]
        .as_array()
        .ok_or(ProvError::BadStageB)?;
    if labellers.is_empty()
        || labellers
            .iter()
            .any(|l| l.as_str().is_none_or(|s| s.is_empty()))
    {
        return Err(ProvError::BadStageB);
    }
    if !matches!(stage_b["confidence"].as_str(), Some("high" | "low")) {
        return Err(ProvError::BadStageB);
    }
    // Source refs: only pr / fix_commit / issue may ride along.
    let refs = obj["source_refs"].as_object().ok_or(ProvError::BadField {
        field: "source_refs",
    })?;
    for key in refs.keys() {
        if !matches!(key.as_str(), "pr" | "fix_commit" | "issue") {
            return Err(ProvError::UnknownKey(key.clone()));
        }
    }
    if let Some(fc) = refs.get("fix_commit") {
        if !fc.as_str().is_some_and(is_sha_like) {
            return Err(ProvError::BadSha {
                field: "fix_commit",
            });
        }
    }
    Ok(())
}

/// Case-level GT1 B2 check: provenance valid AND every expected
/// finding's `origin` agrees with provenance `source_kind` — the
/// corpus-open agreement the B1 scorer-side refusal pairs with,
/// with provenance as the meta-side authority.
fn validate_case_v2(meta: &Value, expected: &Value) -> Result<(), ProvError> {
    validate_provenance(meta)?;
    let case_id = case_id_of(meta);
    let kind = meta["provenance"]["source_kind"]
        .as_str()
        .expect("validated vocab");
    let want_origin = provenance_origin(kind).expect("validated vocab");
    for finding in expected["findings"].as_array().cloned().unwrap_or_default() {
        if finding["origin"].as_str() != Some(want_origin) {
            return Err(ProvError::OriginProvenanceMismatch { case_id });
        }
    }
    Ok(())
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct GoldCounts {
    total: usize,
    by_severity: BTreeMap<String, usize>,
    by_category: BTreeMap<String, usize>,
    synthetic: usize,
}

/// Recompute freeze-manifest v2 counts from validated cases and
/// enforce the synthetic cap (≤20% of golds, spec §7) at freeze
/// time. Returns the counts plus the manifest fragment to pin.
fn freeze_counts(cases: &[(Value, Value)]) -> Result<(GoldCounts, Value), ProvError> {
    let mut counts = GoldCounts::default();
    for (meta, expected) in cases {
        validate_case_v2(meta, expected)?;
        let kind = meta["provenance"]["source_kind"]
            .as_str()
            .expect("validated vocab");
        for finding in expected["findings"].as_array().cloned().unwrap_or_default() {
            counts.total += 1;
            if kind == "synthetic-seeded" {
                counts.synthetic += 1;
            }
            if let Some(sev) = finding["severity"].as_str() {
                *counts.by_severity.entry(sev.to_string()).or_default() += 1;
            }
            if let Some(cat) = finding["category"].as_str() {
                *counts.by_category.entry(cat.to_string()).or_default() += 1;
            }
        }
    }
    if counts.total > 0 && counts.synthetic * 100 > 20 * counts.total {
        return Err(ProvError::SyntheticCapExceeded {
            synthetic: counts.synthetic,
            total: counts.total,
        });
    }
    let fragment = json!({
        "gold_counts": {
            "total": counts.total,
            "by_severity": counts.by_severity,
            "by_category": counts.by_category,
        },
        "source_counts": {
            "synthetic_seeded": counts.synthetic,
            "real": counts.total - counts.synthetic,
        },
    });
    Ok((counts, fragment))
}

fn check_manifest_counts(manifest: &Value, cases: &[(Value, Value)]) -> Result<(), ProvError> {
    let (_, fragment) = freeze_counts(cases)?;
    if manifest["gold_counts"] != fragment["gold_counts"] {
        return Err(ProvError::ManifestMismatch {
            field: "gold_counts",
        });
    }
    if manifest["source_counts"] != fragment["source_counts"] {
        return Err(ProvError::ManifestMismatch {
            field: "source_counts",
        });
    }
    Ok(())
}

fn git_out(dir: &Path, args: &[&str]) -> Option<String> {
    let out = Command::new("git")
        .current_dir(dir)
        .env_remove("GIT_CONFIG_GLOBAL")
        .env_remove("GIT_CONFIG_SYSTEM")
        .args(args)
        .output()
        .ok()?;
    if out.status.success() {
        Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
    } else {
        None
    }
}

/// Merge-parents reconstruction (spec §3.2): for a merge commit,
/// the reviewed diff's merge-base is recomputed as
/// `git merge-base <first-parent> <second-parent>` — base tip and
/// head tip as of the merge.
fn reconstruct_merge_base(repo: &Path, merge_commit: &str) -> Option<String> {
    let parents = git_out(repo, &["rev-list", "--parents", "-n", "1", merge_commit])?;
    let parts: Vec<&str> = parents.split_whitespace().collect();
    if parts.len() != 3 {
        return None;
    }
    git_out(repo, &["merge-base", parts[1], parts[2]])
}

fn classify_merge_base_source(recorded: &str, reconstructed: Option<&str>) -> &'static str {
    match reconstructed {
        Some(r) if r == recorded => "merge-parents",
        _ => "reconstructed",
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct LabelRow {
    case_id: String,
    category: String,
    severity: String,
}

#[derive(Clone, Debug, PartialEq)]
struct AgreementReport {
    total: usize,
    agree: usize,
    /// Cohen's kappa over joint category|severity labels.
    kappa: f64,
    /// Case ids routed to the uncertain bucket: labellers
    /// disagree, either side recorded low confidence (§8), or
    /// the case is unpaired (labelled by only one labeller — a
    /// missing pair is never agreement). Low-confidence and
    /// unpaired routing do not enter kappa/agree, which are
    /// computed over complete pairs only.
    uncertain: Vec<String>,
}

/// Stage-B blind-pair agreement (spec §8): pairs labels by
/// case_id, computes Cohen's kappa on joint labels, and routes
/// disagreements plus low-confidence labels to uncertain.
fn agreement_report(
    a: &[LabelRow],
    b: &[LabelRow],
    low_a: &BTreeSet<String>,
    low_b: &BTreeSet<String>,
) -> AgreementReport {
    let by_id_b: HashMap<&str, &LabelRow> = b.iter().map(|r| (r.case_id.as_str(), r)).collect();
    let mut total = 0usize;
    let mut agree = 0usize;
    let mut uncertain: Vec<String> = Vec::new();
    let mut marginal_a: HashMap<String, usize> = HashMap::new();
    let mut marginal_b: HashMap<String, usize> = HashMap::new();
    for ra in a {
        let Some(rb) = by_id_b.get(ra.case_id.as_str()) else {
            continue;
        };
        total += 1;
        let la = format!("{}|{}", ra.category, ra.severity);
        let lb = format!("{}|{}", rb.category, rb.severity);
        *marginal_a.entry(la.clone()).or_default() += 1;
        *marginal_b.entry(lb.clone()).or_default() += 1;
        let same = la == lb;
        if same {
            agree += 1;
        }
        if !same || low_a.contains(&ra.case_id) || low_b.contains(&ra.case_id) {
            uncertain.push(ra.case_id.clone());
        }
    }
    // Unpaired labels (present for exactly one labeller) route
    // uncertain: without this, stage_b_states would emit
    // Adjudicated for a case with no complete pair.
    let ids_a: BTreeSet<&str> = a.iter().map(|r| r.case_id.as_str()).collect();
    let ids_b: BTreeSet<&str> = b.iter().map(|r| r.case_id.as_str()).collect();
    for id in ids_a.symmetric_difference(&ids_b) {
        uncertain.push((*id).to_string());
    }
    uncertain.sort();
    let kappa = if total == 0 {
        0.0
    } else {
        let po = agree as f64 / total as f64;
        let mut pe = 0.0f64;
        for (label, na) in &marginal_a {
            if let Some(nb) = marginal_b.get(label) {
                pe += (*na as f64 / total as f64) * (*nb as f64 / total as f64);
            }
        }
        if (1.0 - pe).abs() < f64::EPSILON {
            1.0
        } else {
            (po - pe) / (1.0 - pe)
        }
    };
    AgreementReport {
        total,
        agree,
        kappa,
        uncertain,
    }
}

/// Stage-B outcomes as label states for the 15% freeze gate:
/// agreement -> Adjudicated, routed uncertain -> Uncertain.
fn stage_b_states(report: &AgreementReport, case_ids: &[String]) -> Vec<LabelState> {
    case_ids
        .iter()
        .map(|id| {
            if report.uncertain.contains(id) {
                LabelState::Uncertain
            } else {
                LabelState::Adjudicated
            }
        })
        .collect()
}

fn gt1_mini_case(
    case_id: &str,
    source_kind: &str,
    severity: &str,
    category: &str,
) -> (Value, Value) {
    let sha = "a".repeat(40);
    let meta = json!({
        "case_id": case_id,
        "provenance": {
            "source_kind": source_kind,
            "repo": "jrpbuilds/caduceus",
            "source_refs": {"pr": 1, "fix_commit": &sha},
            "reviewed_head_sha": &sha,
            "merge_base_sha": &sha,
            "merge_base_source": "merge-parents",
            "base_branch": "main",
            "fix_head_sha": &sha,
            "review_run_id": null,
            "capture_group_rule": "latest finished_at <= completed_at",
            "chosen_capture_id": null,
            "lag_days": 3,
            "pr_text": "current-not-at-review",
            "licence": "MIT",
            "tuning_uses": 0,
            "stage_b": {"labellers": ["op-a", "op-b"], "confidence": "high"},
            "adjudicated_at": "2026-12-18",
            "dedup_note": "",
        },
    });
    let origin = provenance_origin(source_kind).expect("mini kind");
    let expected = json!({
        "expected_no_findings": false,
        "findings": [{
            "category": category, "path": "src/a.rs", "line": 10,
            "symbol": null, "severity": severity, "source": "hand",
            "legacy": false, "origin": origin,
        }],
        "label_version": 1,
    });
    (meta, expected)
}

#[test]
fn gt1_b2_provenance_v2_validates_and_agrees() {
    // Literal vocabulary pins (gen-1 #675): GT1 expected-finding
    // origin is `real` | `synthetic-seeded` (B1 matcher vocab),
    // NOT the v1 seed index vocab `real` | `synthetic`.
    assert_eq!(provenance_origin("gt2-escape"), Some("real"));
    assert_eq!(provenance_origin("postmerge-fix"), Some("real"));
    assert_eq!(
        provenance_origin("synthetic-seeded"),
        Some("synthetic-seeded")
    );
    assert_eq!(
        provenance_origin("synthetic"),
        None,
        "v1 seed vocab is not a GT1 source_kind"
    );
    for kind in ["gt2-escape", "postmerge-fix", "synthetic-seeded"] {
        let (meta, expected) = gt1_mini_case("case-gt1-x", kind, "blocking", "correctness");
        assert!(validate_case_v2(&meta, &expected).is_ok(), "{kind}");
    }
}

#[test]
fn gt1_b2_provenance_refusals() {
    let (meta, _) = gt1_mini_case("case-gt1-x", "gt2-escape", "blocking", "correctness");
    let mut unknown = meta.clone();
    unknown["provenance"]["zzz"] = json!(1);
    assert_eq!(
        validate_provenance(&unknown),
        Err(ProvError::UnknownKey("zzz".to_string()))
    );
    let mut missing = meta.clone();
    missing["provenance"]
        .as_object_mut()
        .expect("obj")
        .remove("licence");
    assert_eq!(
        validate_provenance(&missing),
        Err(ProvError::MissingKey("licence"))
    );
    let mut bad_kind = meta.clone();
    bad_kind["provenance"]["source_kind"] = json!("partner-repo");
    assert_eq!(
        validate_provenance(&bad_kind),
        Err(ProvError::BadVocab {
            field: "source_kind",
            value: "partner-repo".to_string(),
        })
    );
    let mut bad_sha = meta.clone();
    bad_sha["provenance"]["merge_base_sha"] = json!("abc");
    assert_eq!(
        validate_provenance(&bad_sha),
        Err(ProvError::BadSha {
            field: "merge_base_sha"
        })
    );
    let mut bad_tuning = meta.clone();
    bad_tuning["provenance"]["tuning_uses"] = json!(-1);
    assert_eq!(
        validate_provenance(&bad_tuning),
        Err(ProvError::BadField {
            field: "tuning_uses"
        })
    );
    let mut bad_stage_b = meta.clone();
    bad_stage_b["provenance"]["stage_b"]["confidence"] = json!("sure");
    assert_eq!(validate_provenance(&bad_stage_b), Err(ProvError::BadStageB));
    let mut no_provenance = meta.clone();
    no_provenance
        .as_object_mut()
        .expect("obj")
        .remove("provenance");
    assert_eq!(
        validate_provenance(&no_provenance),
        Err(ProvError::MissingProvenance {
            case_id: "case-gt1-x".to_string(),
        })
    );
}

#[test]
fn gt1_b2_origin_provenance_mismatch_both_directions() {
    let (meta, mut expected) = gt1_mini_case("case-gt1-x", "gt2-escape", "warning", "security");
    expected["findings"][0]["origin"] = json!("synthetic-seeded");
    assert_eq!(
        validate_case_v2(&meta, &expected),
        Err(ProvError::OriginProvenanceMismatch {
            case_id: "case-gt1-x".to_string(),
        })
    );
    let (meta, mut expected) =
        gt1_mini_case("case-gt1-y", "synthetic-seeded", "warning", "security");
    expected["findings"][0]["origin"] = json!("real");
    assert_eq!(
        validate_case_v2(&meta, &expected),
        Err(ProvError::OriginProvenanceMismatch {
            case_id: "case-gt1-y".to_string(),
        })
    );
}

#[test]
fn gt1_b2_freeze_counts_cap_and_manifest_check() {
    let mut cases: Vec<(Value, Value)> = (0..4)
        .map(|i| {
            gt1_mini_case(
                &format!("case-r{i}"),
                "gt2-escape",
                "blocking",
                "correctness",
            )
        })
        .collect();
    cases.push(gt1_mini_case(
        "case-s0",
        "synthetic-seeded",
        "warning",
        "tests",
    ));
    let (counts, fragment) = freeze_counts(&cases).expect("1/5 synthetic is at cap, passes");
    assert_eq!(counts.total, 5);
    assert_eq!(counts.synthetic, 1);
    assert_eq!(counts.by_severity.get("blocking"), Some(&4));
    assert_eq!(fragment["source_counts"]["real"], 4);
    let mut manifest = json!({});
    manifest
        .as_object_mut()
        .expect("obj")
        .extend(fragment.as_object().expect("obj").clone());
    assert!(check_manifest_counts(&manifest, &cases).is_ok());
    manifest["gold_counts"]["total"] = json!(99);
    assert_eq!(
        check_manifest_counts(&manifest, &cases),
        Err(ProvError::ManifestMismatch {
            field: "gold_counts"
        })
    );
    cases.push(gt1_mini_case(
        "case-s1",
        "synthetic-seeded",
        "warning",
        "tests",
    ));
    assert_eq!(
        freeze_counts(&cases).unwrap_err(),
        ProvError::SyntheticCapExceeded {
            synthetic: 2,
            total: 6
        }
    );
}

#[test]
fn gt1_b2_merge_base_reconstruction_from_merge_parents() {
    let dir = std::env::temp_dir().join(format!("gt1-b2-mergebase-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("mkdir");
    git_run(&dir, &["init", "-q", "-b", "main"]);
    git_run(&dir, &["config", "user.email", "t@example.com"]);
    git_run(&dir, &["config", "user.name", "t"]);
    std::fs::write(dir.join("a.txt"), "base\n").expect("a");
    git_run(&dir, &["add", "."]);
    git_run(&dir, &["commit", "-q", "-m", "base"]);
    git_run(&dir, &["checkout", "-q", "-b", "feature"]);
    std::fs::write(dir.join("b.txt"), "feat\n").expect("b");
    git_run(&dir, &["add", "."]);
    git_run(&dir, &["commit", "-q", "-m", "feat"]);
    let head = git_out(&dir, &["rev-parse", "HEAD"]).expect("head");
    git_run(&dir, &["checkout", "-q", "main"]);
    std::fs::write(dir.join("c.txt"), "main\n").expect("c");
    git_run(&dir, &["add", "."]);
    git_run(&dir, &["commit", "-q", "-m", "main2"]);
    let base_tip = git_out(&dir, &["rev-parse", "HEAD"]).expect("base tip");
    let recorded = git_out(&dir, &["merge-base", &head, &base_tip]).expect("recorded");
    git_run(&dir, &["merge", "-q", "--no-ff", "-m", "merge", &head]);
    let merge_commit = git_out(&dir, &["rev-parse", "HEAD"]).expect("merge commit");
    let reconstructed = reconstruct_merge_base(&dir, &merge_commit);
    assert_eq!(reconstructed.as_deref(), Some(recorded.as_str()));
    assert_eq!(
        classify_merge_base_source(&recorded, reconstructed.as_deref()),
        "merge-parents"
    );
    assert_eq!(
        classify_merge_base_source(&"0".repeat(40), reconstructed.as_deref()),
        "reconstructed"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn gt1_b2_stage_b_agreement_kappa_and_gate_routing() {
    let row = |id: &str, cat: &str, sev: &str| LabelRow {
        case_id: id.to_string(),
        category: cat.to_string(),
        severity: sev.to_string(),
    };
    let a = vec![
        row("c1", "correctness", "blocking"),
        row("c2", "correctness", "blocking"),
        row("c3", "security", "warning"),
        row("c4", "security", "warning"),
    ];
    let mut b = a.clone();
    b[3] = row("c4", "correctness", "blocking");
    let low_b: BTreeSet<String> = ["c2".to_string()].into_iter().collect();
    let report = agreement_report(&a, &b, &BTreeSet::new(), &low_b);
    assert_eq!((report.total, report.agree), (4, 3));
    // po=3/4; marginals A {cb:2, sw:2}, B {cb:3, sw:1};
    // pe=(2/4)(3/4)+(2/4)(1/4)=1/2; kappa=(.75-.5)/(1-.5)=1/2.
    assert!((report.kappa - 0.5).abs() < 1e-9, "kappa={}", report.kappa);
    assert_eq!(
        report.uncertain,
        vec!["c2".to_string(), "c4".to_string()],
        "disagreement c4 plus low-confidence c2 route uncertain"
    );
    let ids: Vec<String> = ["c1", "c2", "c3", "c4"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    let states = stage_b_states(&report, &ids);
    assert_eq!(
        states,
        vec![
            LabelState::Adjudicated,
            LabelState::Uncertain,
            LabelState::Adjudicated,
            LabelState::Uncertain,
        ]
    );
    assert!(
        !freeze_permitted(&states),
        "2/4 uncertain breaches the 15% gate"
    );
    let identical = agreement_report(&a, &a, &BTreeSet::new(), &BTreeSet::new());
    assert_eq!((identical.total, identical.agree), (4, 4));
    assert!((identical.kappa - 1.0).abs() < 1e-9);
    assert!(identical.uncertain.is_empty());
}

#[test]
fn gt1_b2_stage_b_unpaired_labels_route_uncertain() {
    // Gen-1 #675: a case labelled by only one labeller must
    // never read as agreement (stage_b_states would otherwise
    // emit Adjudicated for a case with no complete pair).
    let row = |id: &str| LabelRow {
        case_id: id.to_string(),
        category: "correctness".to_string(),
        severity: "blocking".to_string(),
    };
    let a = vec![row("c1"), row("c2")]; // c1 A-only
    let b = vec![row("c2"), row("c3")]; // c3 B-only
    let report = agreement_report(&a, &b, &BTreeSet::new(), &BTreeSet::new());
    assert_eq!(
        (report.total, report.agree),
        (1, 1),
        "kappa over the one pair"
    );
    assert_eq!(
        report.uncertain,
        vec!["c1".to_string(), "c3".to_string()],
        "both unpaired directions route uncertain"
    );
    let ids: Vec<String> = ["c1", "c2", "c3"].iter().map(|s| s.to_string()).collect();
    assert_eq!(
        stage_b_states(&report, &ids),
        vec![
            LabelState::Uncertain,
            LabelState::Adjudicated,
            LabelState::Uncertain,
        ]
    );
}

// ---------------------------------------------------------------- GT1 B4 adoption decision

/// Locked CP4 D6 margin in percentage points:
/// M(N) = max(2pt, 10pt * sqrt(100 / N)). At the provisional
/// N=25 bar M=20pt — stated plainly in every readout. N=0 has
/// no corpus to protect: the margin is unbounded, so the
/// standard path can never adopt on no data.
fn margin_m(n_gold: usize) -> f64 {
    if n_gold == 0 {
        return f64::INFINITY;
    }
    (10.0 * (100.0 / n_gold as f64).sqrt()).max(2.0)
}

/// SplitMix64: tiny deterministic PRNG so bootstrap readouts
/// are reproducible from their seed (no rand dependency).
struct SplitMix64(u64);

impl SplitMix64 {
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
}

/// One PR cluster of paired per-unit outcomes
/// `(baseline_hit, candidate_hit)`. The cluster (PR) is the
/// resampling unit: cases from one PR are not independent.
type PairedCluster = (String, Vec<(bool, bool)>);

/// Paired-diff PR-cluster bootstrap (primary interval):
/// resample clusters with replacement, recompute the
/// candidate-minus-baseline hit-rate diff in percentage
/// points per replicate, return the percentile 95% interval.
/// No clusters/units/iterations yields the uninformative
/// (-inf, +inf), which the decision rule reads as
/// no-decision. Deterministic for a given seed.
fn paired_cluster_bootstrap(
    clusters: &[PairedCluster],
    iterations: usize,
    seed: u64,
) -> (f64, f64) {
    let total_units: usize = clusters.iter().map(|(_, units)| units.len()).sum();
    if clusters.is_empty() || total_units == 0 || iterations == 0 {
        return (f64::NEG_INFINITY, f64::INFINITY);
    }
    // Empty clusters carry no units; drop them so a replicate
    // can never resample its way to zero units (NaN diff).
    let clusters: Vec<&PairedCluster> = clusters
        .iter()
        .filter(|(_, units)| !units.is_empty())
        .collect();
    let mut rng = SplitMix64(seed);
    let mut diffs: Vec<f64> = Vec::with_capacity(iterations);
    for _ in 0..iterations {
        let (mut base_hits, mut cand_hits, mut tot) = (0i64, 0i64, 0i64);
        for _ in 0..clusters.len() {
            let idx = (rng.next_u64() % clusters.len() as u64) as usize;
            for &(base, cand) in &clusters[idx].1 {
                base_hits += i64::from(base);
                cand_hits += i64::from(cand);
                tot += 1;
            }
        }
        diffs.push(100.0 * (cand_hits - base_hits) as f64 / tot as f64);
    }
    diffs.sort_by(|a, b| a.partial_cmp(b).expect("finite diffs"));
    let lo_idx = (0.025 * (iterations - 1) as f64).floor() as usize;
    let hi_idx = (0.975 * (iterations - 1) as f64).ceil() as usize;
    (diffs[lo_idx], diffs[hi_idx])
}

/// Wilson score interval at 95% (z = 1.959964). Appendix
/// only: assumes iid units, so it understates uncertainty
/// under PR clustering — never the headline interval.
fn wilson_interval(k: usize, n: usize) -> (f64, f64) {
    if n == 0 {
        return (0.0, 1.0);
    }
    let z = 1.959_964_f64;
    let n = n as f64;
    let p = k as f64 / n;
    let denom = 1.0 + z * z / n;
    let centre = (p + z * z / (2.0 * n)) / denom;
    let half = z * (p * (1.0 - p) / n + z * z / (4.0 * n * n)).sqrt() / denom;
    (centre - half, centre + half)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AdoptionDecision {
    Adopt,
    Reject,
    NoDecision,
}

/// Inputs to the three-way adoption decision. CIs are
/// paired-diff percentage-point intervals (candidate minus
/// baseline); the recall CI is over gold units, the
/// precision CI over predicted blocking units.
#[derive(Clone, Copy, Debug)]
struct AdoptionInputs {
    recall_ci: (f64, f64),
    precision_ci: (f64, f64),
    n_gold: usize,
    /// Waste saving measured from captures, not asserted.
    saving_proven: bool,
    /// CP4 coverage carve-out claim: pure waste fix that
    /// cannot affect coverage (burden on the claimant).
    carve_out: bool,
    tuning_uses: u64,
    /// Wilson appendix interval for the recall rate.
    recall_wilson: (f64, f64),
}

/// Three-way rule (P5-reframed): adopt iff recall lower
/// bound > -M(N) AND blocking-precision lower bound > -M(N)
/// AND the saving is capture-proven; reject iff recall
/// upper bound < 0; otherwise no-decision (collect the next
/// batch or a recorded risk acceptance). The coverage
/// carve-out bypasses the GT delta only with capture-proven
/// saving — without that proof there is no bypass.
fn adoption_decision(inputs: &AdoptionInputs) -> AdoptionDecision {
    if inputs.carve_out && inputs.saving_proven {
        return AdoptionDecision::Adopt;
    }
    if inputs.n_gold == 0 {
        return AdoptionDecision::NoDecision;
    }
    let m = margin_m(inputs.n_gold);
    if inputs.saving_proven && inputs.recall_ci.0 > -m && inputs.precision_ci.0 > -m {
        return AdoptionDecision::Adopt;
    }
    if inputs.recall_ci.1 < 0.0 {
        return AdoptionDecision::Reject;
    }
    AdoptionDecision::NoDecision
}

fn render_adoption_readout(inputs: &AdoptionInputs) -> String {
    let m = margin_m(inputs.n_gold);
    let verdict = match adoption_decision(inputs) {
        AdoptionDecision::Adopt => "ADOPT",
        AdoptionDecision::Reject => "REJECT",
        AdoptionDecision::NoDecision => "NO-DECISION",
    };
    let mut lines = vec![
        format!(
            "paired readout (PR-cluster bootstrap): recall delta {:+.1}pt..{:+.1}pt, blocking-precision delta {:+.1}pt..{:+.1}pt",
            inputs.recall_ci.0, inputs.recall_ci.1, inputs.precision_ci.0, inputs.precision_ci.1,
        ),
        format!("margin M(N)={m:.1}pt at N={}", inputs.n_gold),
        format!("verdict: {verdict}"),
    ];
    if inputs.carve_out && inputs.saving_proven {
        lines.push("path: coverage carve-out — pure waste fix, burden on the claimant".to_string());
    } else if inputs.carve_out {
        lines.push(
            "path: coverage carve-out claim not honoured — waste saving unproven".to_string(),
        );
    }
    if inputs.n_gold < 50 {
        lines.push("provisional — single-repo corpus".to_string());
    }
    if inputs.tuning_uses > 0 {
        lines.push("selected-on-corpus".to_string());
    }
    lines.push(format!(
        "Wilson appendix (iid-assumed): recall {:.1}%..{:.1}%",
        inputs.recall_wilson.0 * 100.0,
        inputs.recall_wilson.1 * 100.0,
    ));
    lines.join("\n")
}

/// Adoption on a corpus case is a tuning use: increment the
/// provenance counter so later readouts label the batch
/// selected-on-corpus instead of pretending a fresh holdout.
fn record_tuning_use(case: &mut Value) -> Result<(), ProvError> {
    let Some(slot) = case.pointer_mut("/provenance/tuning_uses") else {
        return Err(ProvError::MissingKey("tuning_uses"));
    };
    let Some(cur) = slot.as_u64() else {
        return Err(ProvError::BadField {
            field: "tuning_uses",
        });
    };
    *slot = json!(cur + 1);
    Ok(())
}

#[test]
fn gt1_b4_margin_m_known_values() {
    assert_eq!(margin_m(25), 20.0);
    assert_eq!(margin_m(100), 10.0);
    assert_eq!(margin_m(400), 5.0);
    assert!((margin_m(2500) - 2.0).abs() < 1e-9, "floor reached at 2500");
    assert_eq!(margin_m(3000), 2.0);
    assert_eq!(margin_m(10000), 2.0);
    assert!(margin_m(0).is_infinite());
    assert!(margin_m(25) > margin_m(50) && margin_m(50) > margin_m(100));
}

#[test]
fn gt1_b4_bootstrap_known_answer_and_edges() {
    let clusters: Vec<PairedCluster> = vec![
        (
            "pr-101".to_string(),
            vec![(true, true), (true, false), (false, false)],
        ),
        ("pr-102".to_string(), vec![(true, true), (true, true)]),
        ("pr-103".to_string(), vec![(false, true)]),
        (
            "pr-104".to_string(),
            vec![(true, false), (false, false), (false, false), (true, true)],
        ),
    ];
    // Known answer: SplitMix64 seed 42, 2000 replicates —
    // percentile diffs land exactly on -200/7 and +200/6 pt.
    let (lo, hi) = paired_cluster_bootstrap(&clusters, 2000, 42);
    assert!((lo - (-200.0 / 7.0)).abs() < 1e-9, "lo={lo}");
    assert!((hi - (200.0 / 6.0)).abs() < 1e-9, "hi={hi}");
    // Deterministic per seed.
    assert_eq!(paired_cluster_bootstrap(&clusters, 2000, 42), (lo, hi));

    // Identical arms: every replicate diff is exactly 0.
    let same: Vec<PairedCluster> = vec![
        ("pr-1".to_string(), vec![(true, true), (false, false)]),
        ("pr-2".to_string(), vec![(true, true)]),
    ];
    assert_eq!(paired_cluster_bootstrap(&same, 500, 7), (0.0, 0.0));

    // One cluster: no resampling variation, CI collapses to
    // the observed diff.
    let single: Vec<PairedCluster> =
        vec![("pr-1".to_string(), vec![(true, false), (false, false)])];
    assert_eq!(paired_cluster_bootstrap(&single, 500, 7), (-50.0, -50.0));

    // No data: uninformative interval.
    assert_eq!(
        paired_cluster_bootstrap(&[], 500, 7),
        (f64::NEG_INFINITY, f64::INFINITY)
    );

    // Empty clusters mixed with unit-bearing ones: dropped
    // before resampling, so no replicate lands on zero units.
    let mixed: Vec<PairedCluster> = vec![
        ("pr-empty".to_string(), vec![]),
        ("pr-1".to_string(), vec![(true, false)]),
    ];
    assert_eq!(paired_cluster_bootstrap(&mixed, 100, 0), (-100.0, -100.0));
}

#[test]
fn gt1_b4_wilson_known_answers() {
    let (lo, hi) = wilson_interval(8, 10);
    assert!((lo - 0.4901624691221323).abs() < 1e-12, "lo={lo}");
    assert!((hi - 0.9433178490622331).abs() < 1e-12, "hi={hi}");
    let (lo, hi) = wilson_interval(0, 25);
    assert!(lo.abs() < 1e-12, "lo={lo}");
    assert!((hi - 0.13319225276039096).abs() < 1e-12, "hi={hi}");
    assert_eq!(wilson_interval(3, 0), (0.0, 1.0));
}

fn gt1_b4_inputs(recall_ci: (f64, f64), precision_ci: (f64, f64)) -> AdoptionInputs {
    AdoptionInputs {
        recall_ci,
        precision_ci,
        n_gold: 100,
        saving_proven: true,
        carve_out: false,
        tuning_uses: 0,
        recall_wilson: (0.4, 0.6),
    }
}

#[test]
fn gt1_b4_three_way_decision_table() {
    // Adopt: both lower bounds inside -M(100) = -10pt, saving proven.
    assert_eq!(
        adoption_decision(&gt1_b4_inputs((-5.0, 8.0), (-3.0, 4.0))),
        AdoptionDecision::Adopt
    );
    // Precision companion gate blocks adoption (no reject:
    // recall upper bound is still positive).
    assert_eq!(
        adoption_decision(&gt1_b4_inputs((-5.0, 8.0), (-15.0, 0.0))),
        AdoptionDecision::NoDecision
    );
    // Unproven saving blocks adoption even with benign CIs.
    let mut unproven = gt1_b4_inputs((-5.0, 8.0), (-3.0, 4.0));
    unproven.saving_proven = false;
    assert_eq!(adoption_decision(&unproven), AdoptionDecision::NoDecision);
    // Reject: recall upper bound below zero.
    assert_eq!(
        adoption_decision(&gt1_b4_inputs((-20.0, -1.0), (-3.0, 4.0))),
        AdoptionDecision::Reject
    );
    // Middle: lower bound beyond -M but upper bound positive.
    assert_eq!(
        adoption_decision(&gt1_b4_inputs((-15.0, 5.0), (-3.0, 4.0))),
        AdoptionDecision::NoDecision
    );
    // Provisional N=25 (M=20pt): the same delta adopts.
    let mut provisional = gt1_b4_inputs((-15.0, 5.0), (-3.0, 4.0));
    provisional.n_gold = 25;
    assert_eq!(adoption_decision(&provisional), AdoptionDecision::Adopt);
    // Carve-out with proven saving bypasses the GT delta.
    let mut carve = gt1_b4_inputs((-30.0, -5.0), (-30.0, -5.0));
    carve.carve_out = true;
    assert_eq!(adoption_decision(&carve), AdoptionDecision::Adopt);
    // Carve-out claimed without the waste proof: no bypass,
    // and the negative paired readout rejects.
    let mut carve_unproven = carve;
    carve_unproven.saving_proven = false;
    assert_eq!(adoption_decision(&carve_unproven), AdoptionDecision::Reject);
    // No golds: standard path never adopts, whatever the CIs say.
    let mut empty = gt1_b4_inputs((0.0, 0.0), (0.0, 0.0));
    empty.n_gold = 0;
    assert_eq!(adoption_decision(&empty), AdoptionDecision::NoDecision);
}

#[test]
fn gt1_b4_readout_labels_and_tuning_use() {
    let mut inputs = gt1_b4_inputs((-15.0, 5.0), (-3.0, 4.0));
    inputs.n_gold = 25;
    inputs.recall_wilson = wilson_interval(20, 25);
    let out = render_adoption_readout(&inputs);
    assert!(out.contains("M(N)=20.0pt at N=25"), "{out}");
    assert!(out.contains("provisional — single-repo corpus"), "{out}");
    assert!(out.contains("Wilson appendix (iid-assumed)"), "{out}");
    assert!(!out.contains("selected-on-corpus"), "{out}");

    inputs.tuning_uses = 2;
    let out = render_adoption_readout(&inputs);
    assert!(out.contains("selected-on-corpus"), "{out}");

    let mut carve = gt1_b4_inputs((-30.0, -5.0), (-30.0, -5.0));
    carve.carve_out = true;
    let out = render_adoption_readout(&carve);
    assert!(out.contains("coverage carve-out"), "{out}");
    assert!(out.contains("burden on the claimant"), "{out}");
    assert!(out.contains("verdict: ADOPT"), "{out}");

    // Carve-out claimed without the waste proof: no bypass
    // line, an explicit not-honoured line instead.
    let mut unproven_carve = gt1_b4_inputs((-30.0, -5.0), (-30.0, -5.0));
    unproven_carve.carve_out = true;
    unproven_carve.saving_proven = false;
    let out = render_adoption_readout(&unproven_carve);
    assert!(out.contains("verdict: REJECT"), "{out}");
    assert!(out.contains("not honoured"), "{out}");
    assert!(!out.contains("path: coverage carve-out —"), "{out}");

    // Adoption increments tuning_uses on the provenance and
    // the incremented case still validates.
    let (mut meta, _) = gt1_mini_case("case-gt1-b4", "gt2-escape", "blocking", "correctness");
    assert_eq!(meta["provenance"]["tuning_uses"], json!(0));
    record_tuning_use(&mut meta).expect("first tuning use");
    assert_eq!(meta["provenance"]["tuning_uses"], json!(1));
    validate_provenance(&meta).expect("incremented case validates");
    record_tuning_use(&mut meta).expect("second tuning use");
    assert_eq!(meta["provenance"]["tuning_uses"], json!(2));

    let (mut bad, _) = gt1_mini_case("case-gt1-b4-bad", "gt2-escape", "blocking", "correctness");
    bad["provenance"]["tuning_uses"] = json!("many");
    assert!(matches!(
        record_tuning_use(&mut bad),
        Err(ProvError::BadField {
            field: "tuning_uses"
        })
    ));
}

// ---------------------------------------------------------------- capture value

#[derive(Clone, Debug)]
struct CapturedBlob {
    value: Value,
    bytes_hash8: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum CaptureError {
    Parse,
}

/// Read landed capture JSON as a value and hash the exact
/// bytes read. No typed capture row is constructed here and
/// unknown keys are preserved in the hash (S7).
fn inspect_capture(bytes: &[u8]) -> Result<CapturedBlob, CaptureError> {
    let value: Value = serde_json::from_slice(bytes).map_err(|_| CaptureError::Parse)?;
    Ok(CapturedBlob {
        value,
        bytes_hash8: hash8(bytes),
    })
}

/// Attempt denominator: cluster representatives, excluding
/// any representative carrying a `span_read` key
/// (present-but-ignored per K3; the key stays in the hashed
/// bytes above, out of the count here only).
fn attempt_denominator(capture: &Value) -> usize {
    let Some(clusters) = capture.get("clusters").and_then(Value::as_array) else {
        return 0;
    };
    clusters
        .iter()
        .filter(|c| {
            let rep = c.get("representative");
            !matches!(rep, Some(r) if r.get("span_read").is_some())
        })
        .count()
}

// ---------------------------------------------------------------- strict prep

const PREP_KEYS: [&str; 8] = [
    "schema_version",
    "target",
    "pr_title",
    "pr_body",
    "discussion",
    "changed_files",
    "skipped_files",
    "prior_findings",
];

#[derive(Clone, Debug, PartialEq, Eq)]
enum PrepError {
    Parse,
    UnknownKey(String),
    MissingKey(&'static str),
}

fn strict_prep_load(bytes: &[u8]) -> Result<Value, PrepError> {
    let value: Value = serde_json::from_slice(bytes).map_err(|_| PrepError::Parse)?;
    let obj = value.as_object().ok_or(PrepError::Parse)?;
    for key in obj.keys() {
        if !PREP_KEYS.contains(&key.as_str()) {
            return Err(PrepError::UnknownKey(key.clone()));
        }
    }
    for key in PREP_KEYS {
        if !obj.contains_key(key) {
            return Err(PrepError::MissingKey(key));
        }
    }
    Ok(value)
}

// ---------------------------------------------------------------- predictions

#[derive(Clone, Debug)]
struct CaseOutcome {
    case_id: String,
    status: String,
    persist_count: usize,
    meta: Value,
    finding_gates: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum PredError {
    UnknownStatus(String),
}

fn status_allowed(status: &str) -> bool {
    matches!(
        status,
        "ok" | "repair-failed"
            | "budget-exhausted"
            | "lane-empty"
            | "timeout"
            | "mirror-unavailable"
    ) || status.starts_with("skipped-oversized:")
}

/// Gate stratum derived from wire fields, mirroring the
/// production provisional derivation arms over JSON values:
/// gate did not run, or a finding gate is gate-off /
/// verifier-error, reads provisional.
fn stratum_of(meta: &Value, finding_gates: &[String]) -> &'static str {
    let gate_ran = meta
        .get("gate_ran")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if !gate_ran
        || finding_gates
            .iter()
            .any(|g| matches!(g.as_str(), "gate_off" | "verifier_error"))
    {
        "provisional"
    } else {
        "gated"
    }
}

fn predictions_artefact(
    outcomes: &[CaseOutcome],
    corpus_hash8: &str,
    rubric_version: u32,
    band_pair: &str,
    verifier_model: &str,
) -> Result<Value, PredError> {
    let mut cases = Vec::with_capacity(outcomes.len());
    for outcome in outcomes {
        if !status_allowed(&outcome.status) {
            return Err(PredError::UnknownStatus(outcome.status.clone()));
        }
        cases.push(json!({
            "case_id": outcome.case_id,
            "status": outcome.status,
            "persist_count": outcome.persist_count,
            "stratum": stratum_of(&outcome.meta, &outcome.finding_gates),
            "mirror_mode": if outcome.status == "mirror-unavailable" { "mirror-unavailable" } else { "degraded" },
        }));
    }
    Ok(json!({
        "corpus_hash8": corpus_hash8,
        "rubric_version": rubric_version,
        "band_pair": band_pair,
        "verifier_model": verifier_model,
        "cases": cases,
    }))
}

// ---------------------------------------------------------------- fixtures

fn golden_cases() -> Vec<Value> {
    vec![
        json!({"case_id": "case-a", "origin": "synthetic", "text": "alpha"}),
        json!({"case_id": "case-b", "origin": "real", "text": "beta"}),
    ]
}

fn golden_manifest(cases: &[Value]) -> CorpusManifest {
    let bytes = canonical_cases_bytes(cases).expect("canonical cases");
    CorpusManifest {
        schema_version: 1,
        rubric_version: RUBRIC_VERSION,
        corpus_hash8: hash8(&bytes),
        cases_sha256: sha256_hex(&bytes),
    }
}

fn git_run(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .current_dir(dir)
        .env_remove("GIT_CONFIG_GLOBAL")
        .env_remove("GIT_CONFIG_SYSTEM")
        .args(args)
        .output()
        .expect("git spawn");
    assert!(out.status.success(), "git {args:?} failed");
}

fn git_status_porcelain(dir: &Path) -> String {
    let out = Command::new("git")
        .current_dir(dir)
        .args(["status", "--porcelain"])
        .output()
        .expect("git status");
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn text_response(body: &str) -> ChatResponse {
    ChatResponse {
        content: Some(body.to_string()),
        tool_calls: Vec::new(),
        raw_message: None,
        usage: None,
        model: "fake-model".to_string(),
        finish_reason: Some("stop".to_string()),
    }
}

// ---------------------------------------------------------------- tests: EA-1/S3/S6

#[test]
fn harness_rubric_version_is_symbolic_v1() {
    assert_eq!(RUBRIC_VERSION, 1);
    assert_eq!(UNCERTAIN_FREEZE_GATE_PCT, 15);
}

#[test]
fn harness_canonical_cases_golden_known_answer() {
    let bytes = canonical_cases_bytes(&golden_cases()).expect("canonical");
    assert_eq!(
        sha256_hex(&bytes),
        "0d8a3629da20e20a8ddac7b743c7cab319a91789666dd014c58f7b8a7c205bed",
        "independent Python canonicalizer (sort_keys, compact, UTF-8, trailing newline)"
    );
    assert_eq!(hash8(&bytes), "0d8a3629");
    assert_eq!(hash8(b""), "e3b0c442", "sha256 empty-vector prefix");
    assert_eq!(
        hash8(&canonical_cases_bytes(&[]).expect("empty")),
        "37517e5f"
    );
    // Key-order and array-order insensitivity (scramble-proof).
    let shuffled = vec![golden_cases()[1].clone(), golden_cases()[0].clone()];
    assert_eq!(canonical_cases_bytes(&shuffled).expect("shuffled"), bytes);
}

#[test]
fn harness_canonical_encoding_refuses_floats_and_hashmap_order() {
    let bad = json!({"case_id": "c", "rate": 0.15});
    assert_eq!(canonical_bytes(&bad), Err(CanonError::Float));
    let mut map: HashMap<String, Value> = HashMap::new();
    for (i, case) in golden_cases().into_iter().enumerate() {
        map.insert(format!("k{i}"), case);
    }
    let via_map: Vec<Value> = map.into_values().collect();
    assert_eq!(
        canonical_cases_bytes(&via_map).expect("via map"),
        canonical_cases_bytes(&golden_cases()).expect("golden"),
        "HashMap iteration order never reaches the hash"
    );
}

#[test]
fn harness_canonical_key_order_pinned_bytewise() {
    // Keys inserted in scrambled order, including a nested
    // object: canonical bytes must be bytewise-sorted at every
    // level. Exact-bytes pin (#571 item 1) over the writer's
    // OUTPUT ordering. Scope note: with this build's serde_json
    // feature set (no preserve_order), Map is a BTreeMap, so
    // insertion order is discarded at construction and the
    // writer's explicit keys.sort() is redundant — removing it
    // leaves these bytes unchanged (mutation a1, recorded in
    // the PR). The pin catches writer ordering regressions
    // that alter output (e.g. reversed sort — mutation a2).
    let mut inner = serde_json::Map::new();
    inner.insert("b".to_string(), json!(2));
    inner.insert("a".to_string(), json!(1));
    let mut outer = serde_json::Map::new();
    outer.insert("text".to_string(), json!("t"));
    outer.insert("origin".to_string(), json!("real"));
    outer.insert("nested".to_string(), Value::Object(inner));
    outer.insert("case_id".to_string(), json!("case-x"));
    let bytes = canonical_bytes(&Value::Object(outer)).expect("canonical");
    assert_eq!(
        bytes,
        b"{\"case_id\":\"case-x\",\"nested\":{\"a\":1,\"b\":2},\"origin\":\"real\",\"text\":\"t\"}"
            .to_vec(),
        "object keys sorted bytewise at every level"
    );
}

#[test]
fn harness_open_refuses_hash_mismatch_at_open() {
    let cases = golden_cases();
    let mut manifest = golden_manifest(&cases);
    manifest.corpus_hash8 = "deadbeef".to_string();
    assert!(matches!(
        open_corpus(&manifest, &cases),
        Err(OpenError::HashMismatch { .. })
    ));
    let mut tampered = cases.clone();
    tampered[0]["text"] = json!("tampered");
    assert!(matches!(
        open_corpus(&golden_manifest(&cases), &tampered),
        Err(OpenError::HashMismatch { .. })
    ));
    assert!(open_corpus(&golden_manifest(&cases), &cases).is_ok());
}

#[test]
fn harness_open_refuses_rubric_and_schema_mismatch() {
    let cases = golden_cases();
    let mut manifest = golden_manifest(&cases);
    manifest.rubric_version = 2;
    assert_eq!(
        open_corpus(&manifest, &cases),
        Err(OpenError::RubricMismatch {
            manifest: 2,
            expected: RUBRIC_VERSION
        })
    );
    let mut manifest = golden_manifest(&cases);
    manifest.schema_version = 99;
    assert!(matches!(
        open_corpus(&manifest, &cases),
        Err(OpenError::SchemaMismatch { manifest: 99 })
    ));
}

// ---------------------------------------------------------------- tests: EA-4 brand

#[test]
fn harness_synthetic_marker_survives_brand_to_manifest() {
    let synth = assemble_case("case-s", &sanitise("demo", Origin::Synthetic));
    let real = assemble_case("case-r", &sanitise("prod", Origin::Real));
    let bytes = canonical_cases_bytes(&[synth.clone(), real.clone()]).expect("canonical");
    let text = String::from_utf8(bytes).expect("utf8");
    assert!(
        text.contains("\"origin\":\"synthetic\""),
        "hashed bytes carry the marker"
    );
    assert_eq!(manifest_counts(&[synth, real]).expect("counts"), (1, 1));
    assert!(shortfall_line(29).is_some());
    assert!(shortfall_line(30).is_none());
}

#[test]
fn harness_promoted_synthetic_without_marker_is_refused() {
    let promoted = json!({"case_id": "case-x", "text": "demo"});
    assert_eq!(
        manifest_counts(std::slice::from_ref(&promoted)),
        Err(OpenError::MissingOrigin {
            case_id: "case-x".to_string()
        })
    );
    let cases = vec![promoted];
    assert!(matches!(
        open_corpus(&golden_manifest(&golden_cases()), &cases),
        Err(OpenError::MissingOrigin { .. })
    ));
}

// ---------------------------------------------------------------- tests: EA-6/S5 resolver

#[test]
fn harness_resolver_precedence_and_default_shape() {
    let repo = fixtures::tempdir("eval-resolver");
    let base = fixtures::tempdir("eval-home");
    let override_dir = base.join("override");
    let xdg = base.join("xdg");
    let home = base.join("home");
    assert!(resolve_eval_home(
        Some(override_dir.clone()),
        Some(xdg.clone()),
        Some(home.clone()),
        &repo
    )
    .expect("override wins")
    .ends_with("override"));
    assert!(
        resolve_eval_home(None, Some(xdg.clone()), Some(home.clone()), &repo)
            .expect("xdg wins")
            .ends_with(Path::new("caduceus").join("eval-corpus"))
    );
    let default = resolve_eval_home(None, None, Some(home.clone()), &repo).expect("home default");
    assert!(default.ends_with(Path::new(".local/share/caduceus/eval-corpus")));
    assert_eq!(
        resolve_eval_home(None, None, None, &repo),
        Err(ResolveError::NoHome {
            searched: vec!["CADUCEUS_EVAL_CORPUS", "XDG_DATA_HOME", "HOME"]
        })
    );
}

#[test]
fn harness_resolver_refuses_repo_tree_from_both_sources() {
    let repo = fixtures::tempdir("eval-repo-refusal");
    git_run(&repo, &["init", "-q"]);
    let inside = repo.join("corpus");
    assert!(matches!(
        resolve_eval_home(Some(inside.clone()), None, None, &repo),
        Err(ResolveError::RepoTreeRefused { .. })
    ));
    assert!(matches!(
        resolve_eval_home(None, Some(repo.clone()), None, &repo),
        Err(ResolveError::RepoTreeRefused { .. })
    ));
    assert_eq!(
        git_status_porcelain(&repo),
        "",
        "refusal writes nothing in-tree"
    );
}

#[test]
fn harness_resolver_canonicalizes_symlink_into_repo() {
    let repo = fixtures::tempdir("eval-repo-symlink");
    git_run(&repo, &["init", "-q"]);
    let link_parent = fixtures::tempdir("eval-link-parent");
    let link = link_parent.join("link");
    std::os::unix::fs::symlink(&repo, &link).expect("symlink into repo");
    let via_link = link.join("corpus");
    assert!(matches!(
        resolve_eval_home(Some(via_link), None, None, &repo),
        Err(ResolveError::RepoTreeRefused { .. })
    ));
    assert_eq!(
        git_status_porcelain(&repo),
        "",
        "symlink refusal leaves repo clean"
    );
}

#[test]
fn harness_staging_dir_is_0700_under_eval_home() {
    let home = fixtures::tempdir("eval-staging");
    let staging = staging_dir(&home);
    ensure_dir_0700(&staging).expect("create staging");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&staging)
            .expect("meta")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o700);
    }
}

// ---------------------------------------------------------------- tests: EA-5/EA-7/S4

#[test]
fn harness_blind_sheet_is_byte_identical_without_gold() {
    let labelled = vec![json!({
        "case_id": "case-a", "path": "src/a.rs", "line": 10, "symbol": null,
        "category": "security", "title": "t", "expected_severity": "blocking",
        "writer": "someone", "gold": "security-blocking",
    })];
    let relabelled = vec![json!({
        "case_id": "case-a", "path": "src/a.rs", "line": 10, "symbol": null,
        "category": "security", "title": "t", "expected_severity": "warning",
        "writer": "someone-else", "gold": "correctness-warning",
    })];
    let a = blind_sheet(&labelled);
    let b = blind_sheet(&relabelled);
    assert_eq!(
        canonical_bytes(&a).expect("sheet a"),
        canonical_bytes(&b).expect("sheet b"),
        "gold-only difference never reaches the sheet"
    );
    parse_blind_sheet(&a).expect("shape ok");
    let mut smuggled = a.clone();
    smuggled[0]["gold"] = json!("blocking");
    assert_eq!(
        parse_blind_sheet(&smuggled),
        Err(SheetError::UnknownKey("gold".to_string()))
    );
}

#[test]
fn harness_blind_sheet_rows_ordered_by_case_id_not_gold() {
    // Multi-row pin (#571 item 1): case_id order, gold order, and
    // input order all differ, so only a case_id sort produces
    // the pinned row sequence. The one-row pin above stays green
    // under a sort-by-gold mutation; this one goes red.
    let labelled = vec![
        json!({"case_id": "case-c", "path": "src/c.rs", "line": 3, "symbol": null,
               "category": "correctness", "title": "t3", "gold": "a-gold"}),
        json!({"case_id": "case-a", "path": "src/a.rs", "line": 1, "symbol": null,
               "category": "security", "title": "t1", "gold": "z-gold"}),
        json!({"case_id": "case-b", "path": "src/b.rs", "line": 2, "symbol": null,
               "category": "performance", "title": "t2", "gold": "m-gold"}),
    ];
    let relabelled: Vec<Value> = labelled
        .iter()
        .map(|c| {
            let mut c = c.clone();
            c["gold"] = json!("relabeled");
            c["expected_severity"] = json!("warning");
            c
        })
        .collect();
    let a = blind_sheet(&labelled);
    let b = blind_sheet(&relabelled);
    assert_eq!(
        canonical_bytes(&a).expect("sheet a"),
        canonical_bytes(&b).expect("sheet b"),
        "gold-only difference never reaches the sheet"
    );
    let order: Vec<&str> = a
        .as_array()
        .expect("rows")
        .iter()
        .map(|r| r["case_id"].as_str().expect("case_id"))
        .collect();
    assert_eq!(
        order,
        vec!["case-a", "case-b", "case-c"],
        "rows sorted by case_id, not gold or input order"
    );
    parse_blind_sheet(&a).expect("shape ok");
}

#[test]
fn harness_adjudication_round_cap_is_mechanical() {
    let two = json!({"case_id": "c", "rounds": [
        {"round": 1, "role": "adjudicator", "outcome": "disputed-pending"},
        {"round": 2, "role": "jake", "outcome": "security-blocking"},
    ]});
    assert_eq!(parse_adjudication_record(&two), Ok(2));
    let three = json!({"case_id": "c", "rounds": [
        {"round": 1, "role": "a", "outcome": "x"},
        {"round": 2, "role": "a", "outcome": "x"},
        {"round": 3, "role": "a", "outcome": "x"},
    ]});
    assert_eq!(
        parse_adjudication_record(&three),
        Err(AdjError::TooManyRounds)
    );
    let smuggled = json!({"case_id": "c", "round_2b": {"outcome": "x"}, "rounds": []});
    assert_eq!(
        parse_adjudication_record(&smuggled),
        Err(AdjError::UnknownKey("round_2b".to_string()))
    );
    let round3 = json!({"case_id": "c", "rounds": [{"round": 3, "role": "a", "outcome": "x"}]});
    assert_eq!(
        parse_adjudication_record(&round3),
        Err(AdjError::RoundOutOfRange)
    );
}

#[test]
fn harness_uncertain_gate_exact_boundary_with_disputed_pending() {
    use LabelState::*;
    // 3 uncertain of 20 labelled (incl. disputed-pending) =
    // exactly 15%: permitted. Excluding disputed-pending
    // would give 3/17 > 15% and block — the pin proves the
    // denominator placement (EB-15).
    let mut states = vec![Hand; 13];
    states.push(Adjudicated);
    states.extend([Uncertain; 3]);
    states.extend([DisputedPending; 3]);
    assert_eq!(uncertain_counts(&states), (3, 20));
    assert!(freeze_permitted(&states), "exactly 15% passes");
    states.push(Uncertain);
    assert!(!freeze_permitted(&states), "above 15% blocks, never warns");
    // weak-github and legacy rows never enter either count.
    let mut with_excluded = states.clone();
    with_excluded.extend([WeakGithub, Legacy]);
    assert_eq!(uncertain_counts(&with_excluded), (4, 21));
    assert!(freeze_permitted(&[]), "empty denominator carries no rate");
}

// ---------------------------------------------------------------- tests: EA-3/S7 capture

const CAPTURE_FIXTURE: &str = "{\"capture_schema_version\":1,\"clusters\":[{\"representative\":{\"finding_id\":\"f1\",\"category\":\"security\"}},{\"representative\":{\"finding_id\":\"f2\",\"category\":\"correctness\",\"span_read\":{\"attempt\":1}}}],\"dropped\":[]}";

#[test]
fn harness_capture_consumed_as_value_span_read_ignored_in_denominator_only() {
    let blob = inspect_capture(CAPTURE_FIXTURE.as_bytes()).expect("parse");
    assert_eq!(
        blob.bytes_hash8, "34cfd34c",
        "hash over bytes read, span_read included"
    );
    assert_eq!(
        attempt_denominator(&blob.value),
        1,
        "span_read representative excluded (K3)"
    );
    let mut tampered = CAPTURE_FIXTURE.as_bytes().to_vec();
    let pos = tampered.iter().position(|b| *b == b'f').expect("byte");
    tampered[pos] = b'g';
    let tampered_blob = inspect_capture(&tampered).expect("parse");
    assert_ne!(tampered_blob.bytes_hash8, blob.bytes_hash8);
}

// ---------------------------------------------------------------- tests: H1/H6

#[test]
fn harness_strict_prep_loader_names_offending_key() {
    let valid = json!({
        "schema_version": 1, "target": {}, "pr_title": "t", "pr_body": "b",
        "discussion": "", "changed_files": [], "skipped_files": [], "prior_findings": [],
    });
    let bytes = serde_json::to_vec(&valid).expect("encode");
    assert!(strict_prep_load(&bytes).is_ok());
    let mut smuggled = valid.clone();
    smuggled["expected"] = json!([]);
    assert_eq!(
        strict_prep_load(&serde_json::to_vec(&smuggled).expect("encode")),
        Err(PrepError::UnknownKey("expected".to_string()))
    );
    let mut short = valid;
    short.as_object_mut().expect("obj").remove("pr_body");
    assert_eq!(
        strict_prep_load(&serde_json::to_vec(&short).expect("encode")),
        Err(PrepError::MissingKey("pr_body"))
    );
}

#[test]
fn harness_predictions_shape_lists_every_case_once() {
    let outcomes = vec![
        CaseOutcome {
            case_id: "c1".to_string(),
            status: "ok".to_string(),
            persist_count: 2,
            meta: json!({"gate_ran": false}),
            finding_gates: Vec::new(),
        },
        CaseOutcome {
            case_id: "c2".to_string(),
            status: "mirror-unavailable".to_string(),
            persist_count: 0,
            meta: json!({"gate_ran": true}),
            finding_gates: vec!["gate_off".to_string()],
        },
        CaseOutcome {
            case_id: "c3".to_string(),
            status: "skipped-oversized:src/big.rs".to_string(),
            persist_count: 0,
            meta: json!({"gate_ran": true}),
            finding_gates: Vec::new(),
        },
    ];
    let artefact = predictions_artefact(&outcomes, "abcd1234", RUBRIC_VERSION, "70/40", "m1")
        .expect("artefact");
    let cases = artefact["cases"].as_array().expect("cases");
    assert_eq!(cases.len(), 3, "zero silent drops");
    assert_eq!(
        cases[0]["stratum"], "provisional",
        "gate-off derives provisional"
    );
    assert_eq!(
        cases[1]["stratum"], "provisional",
        "gate_off finding derives provisional despite gate_ran"
    );
    assert_eq!(cases[1]["mirror_mode"], "mirror-unavailable");
    assert_eq!(artefact["corpus_hash8"], "abcd1234");
    assert_eq!(artefact["rubric_version"], 1);
    let mut bad = outcomes.clone();
    bad[0].status = "whatever".to_string();
    assert!(matches!(
        predictions_artefact(&bad, "abcd1234", 1, "70/40", "m1"),
        Err(PredError::UnknownStatus(_))
    ));
}

// ---------------------------------------------------------------- tests: F1/F2/S1 fake

#[tokio::test]
async fn harness_fake_records_requests_verbatim_f2() {
    let response: CaduceusResult<ChatResponse> = Ok(text_response("{\"findings\":[]}"));
    let client = FakeClient::new(vec![response]);
    let request = ChatRequest {
        model: "distinctive-model".to_string(),
        messages: vec![ChatMessage {
            role: Role::System,
            content: Some("distinctive system".to_string()),
            tool_call_id: None,
            tool_calls: None,
            extra: Default::default(),
        }],
        tools: Vec::new(),
        parallel_tool_calls: false,
        reasoning_effort: Some(ReasoningEffort::High),
        response_format: None,
        tool_choice: Some("distinctive-choice".to_string()),
        max_tokens: Some(4242),
        temperature: Some(0.25),
    };
    let served = client.complete(request.clone(), None).await.expect("serve");
    assert_eq!(served.content.as_deref(), Some("{\"findings\":[]}"));
    let captured = client.captured();
    assert_eq!(captured.len(), 1);
    assert_eq!(
        serde_json::to_string(&captured[0]).expect("encode captured"),
        serde_json::to_string(&request).expect("encode scripted"),
        "recording is verbatim pass-through"
    );
    assert_eq!(client.request_count(), 1);
    assert_eq!(client.scripted_served_count(), 1);
}

#[tokio::test]
async fn harness_fake_zero_live_sends_and_no_repair_consumption_f1() {
    // Mixed valid+malformed candidate document, then the
    // sibling's own scripted reply: the fake serves verbatim
    // in queue order and consumes nothing for repair — the
    // engine-side per-candidate isolation pins run through
    // this same fake in the migrated slice/loop homes
    // (`malformed_candidates_drop_without_consuming_repair`,
    // `loop_malformed_candidate_drops_without_repair`).
    let client = FakeClient::new(vec![
        Ok(text_response("{\"findings\":[{\"id\":\"bad\"}]}")),
        Ok(text_response("{\"verdict\":\"confirmed\"}")),
    ]);
    let mk = |content: &str| ChatRequest {
        model: "fake-model".to_string(),
        messages: vec![ChatMessage::user(content)],
        tools: Vec::new(),
        parallel_tool_calls: false,
        reasoning_effort: None,
        response_format: None,
        tool_choice: None,
        max_tokens: None,
        temperature: None,
    };
    let first = client.complete(mk("doc"), None).await.expect("first");
    let second = client.complete(mk("sibling"), None).await.expect("second");
    assert!(first.content.expect("content").contains("bad"));
    assert_eq!(
        second.content.as_deref(),
        Some("{\"verdict\":\"confirmed\"}")
    );
    assert_eq!(client.request_count(), 2);
    assert_eq!(
        client.scripted_served_count(),
        2,
        "every call served by the in-process fake; zero live sends"
    );
    client.assert_exhausted();
}

#[test]
fn harness_env_resolver_reads_override_first() {
    let repo = fixtures::tempdir("eval-env-resolver");
    let base = fixtures::tempdir("eval-env-home");
    let override_dir = base.join("env-override");
    let saved = std::env::var_os("CADUCEUS_EVAL_CORPUS");
    std::env::set_var("CADUCEUS_EVAL_CORPUS", &override_dir);
    let resolved = resolve_from_env(&repo).expect("env override resolves");
    match saved {
        Some(v) => std::env::set_var("CADUCEUS_EVAL_CORPUS", v),
        None => std::env::remove_var("CADUCEUS_EVAL_CORPUS"),
    }
    assert!(resolved.ends_with("env-override"));
}
