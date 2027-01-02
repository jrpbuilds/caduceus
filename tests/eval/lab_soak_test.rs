//! L2 lab soak runner (soak plan B3 gate): full-engine live
//! runs over the frozen SYN-L2 composite corpus
//! (`l2-composite` stratum, Zone A/B from B2), scored against
//! seeded-defect gold. Extends the
//! `verifier_shadow_test` pattern (env-gated live test,
//! production assemblies over a fixture repo) from
//! verifier-only replay to full `run_engine` passes.
//!
//! Arms (paired, same cases):
//! - A control: path order (S1 sort undone runner-side),
//!   coverage-nudge prototype off.
//! - B order-only: production priority order, off.
//! - C order+nudge: priority order + the coverage-nudge
//!   prototype (`EngineInputs::coverage_nudge_prototype`)
//!   on. The prototype is the S2 candidate and exists only
//!   behind that switch; no capture-schema change rides
//!   here (the fired flag lands with S2's bump, plan B7).
//!
//! Ignored by default; NOTHING in this lane spends. Live
//! run (plan B6, Jake per-gate GO required):
//!   CADUCEUS_LAB_SOAK_LIVE=1 CADUCEUS_LLM_BASE_URL=<v1 url> \
//!   CADUCEUS_LLM_API_KEY=<key> \
//!   cargo test --test lab_soak_test -- --ignored \
//!     --exact lab_soak_live --nocapture
//! Optional env: CADUCEUS_LAB_SOAK_CASES (csv of case ids,
//! zone letters A/B, or `all`; default `all` composites),
//! CADUCEUS_LAB_SOAK_ARMS (csv subset of a,b,c; default
//! a,b,c), CADUCEUS_LAB_SOAK_REPEATS (default 1),
//! CADUCEUS_LAB_SOAK_MODEL / _VERIFIER_MODEL (defaults:
//! CADUCEUS_LLM_MODEL / CADUCEUS_LLM_MODEL_VERIFIER, else
//! the shadow defaults), CADUCEUS_LAB_SOAK_OUT (JSONL row
//! path, appended; default `lab-soak-runs.jsonl`).
//!
//! Each run appends one JSONL row (schema
//! `l2-lab-soak-run/1`) carrying case/zone/shape/arm/
//! repeat, model + verifier model, budgets, capture
//! S5 facts (F/C/reviewable/priority-set/sampled), token
//! spend, per-defect outcomes (placement kind/tercile/
//! rank from corpus meta, found + severity-miss from the
//! matcher: category+path, |delta line| <= 5), and
//! per-lane rounds/examined-priority counts, plus
//! `nudge_fired` / `nudge_round` (B3.1: observed
//! runner-side by wrapping the lab client — see
//! `NudgeSpyClient`). The B4
//! aggregator consumes these rows; this runner does not
//! aggregate them into a ruling.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use caduceus::infra::config::{Config, LlmConfig};
use caduceus::infra::error::CaduceusResult;
use caduceus::llm::client::ChatClient;
use caduceus::llm::types::{ChatMessage, ChatRequest, ChatResponse, Role};
use caduceus::llm::ReqwestChatClient;
use caduceus::repo::mirror::BareMirror;
use caduceus::review::engine::capture::{CaptureRecord, CaptureTruncated};
use caduceus::review::engine::prep::{build_prep, ChangedFile, PrepBundle, PrepInputs};
use caduceus::review::engine::r#loop::{coverage_nudge_should_fire, LoopBudgets};
use caduceus::review::engine::tools::RepoTools;
use caduceus::review::engine::{run_engine, EngineInputs};
use caduceus::review::{Category, Finding, RepositoryId, ReviewTarget, Severity, TokenUsage};
use caduceus::worktree::GitRunner;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

#[path = "../fixtures/mod.rs"]
mod fixtures;
#[path = "../fixtures/git_commit.rs"]
pub mod git_commit;

use fixtures::tempdir;
use git_commit::{commit_eval_allow_empty as commit_all, run_eval_command as run_command};

fn write_file(root: &Path, path: &str, content: &str) {
    let full = root.join(path);
    if let Some(parent) = full.parent() {
        std::fs::create_dir_all(parent).expect("mkdir parent");
    }
    std::fs::write(&full, content).expect("write fixture file");
}

#[derive(serde::Deserialize)]
struct CorpusEntry {
    case_id: String,
    stratum: String,
}

#[derive(serde::Deserialize, Clone)]
struct Placement {
    kind: String,
    path: String,
    rank: u32,
    tercile: String,
}

#[derive(serde::Deserialize)]
struct CaseMeta {
    case_id: String,
    zone: String,
    shape_id: String,
    placements: Vec<Placement>,
}

#[derive(serde::Deserialize, Clone)]
struct ExpectedFinding {
    category: String,
    path: String,
    line: u32,
    severity: String,
}

#[derive(serde::Deserialize)]
struct Expected {
    findings: Vec<ExpectedFinding>,
}

#[derive(serde::Deserialize)]
struct FrozenFile {
    path: String,
    status: char,
    diff: String,
}

#[derive(serde::Deserialize)]
struct FrozenPrep {
    changed_files: Vec<FrozenFile>,
    pr_title: String,
    pr_body: String,
    discussion: String,
}

struct LabCase {
    case_id: String,
    meta: CaseMeta,
    expected: Expected,
    frozen: FrozenPrep,
}

fn corpus_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/eval/fixtures/seed-corpus")
}

fn load_cases() -> Vec<LabCase> {
    let dir = corpus_dir();
    let index: Vec<CorpusEntry> =
        serde_json::from_slice(&std::fs::read(dir.join("cases.json")).expect("read cases.json"))
            .expect("parse cases.json");
    let mut cases: Vec<LabCase> = Vec::new();
    for entry in index.iter().filter(|e| e.stratum == "l2-composite") {
        let case_dir = dir.join("cases").join(&entry.case_id);
        let read = |name: &str| {
            std::fs::read(case_dir.join(name))
                .unwrap_or_else(|e| panic!("read {}: {e}", case_dir.join(name).display()))
        };
        let meta: CaseMeta = serde_json::from_slice(&read("meta.json")).expect("parse meta.json");
        assert_eq!(
            meta.case_id,
            entry.case_id,
            "meta.json case_id drift in {}",
            case_dir.display()
        );
        cases.push(LabCase {
            case_id: entry.case_id.clone(),
            meta,
            expected: serde_json::from_slice(&read("expected.json")).expect("parse expected.json"),
            frozen: serde_json::from_slice(&read("prep.json")).expect("parse prep.json"),
        });
    }
    cases.sort_by(|a, b| a.case_id.cmp(&b.case_id));
    cases
}

/// Rebuild (base, head) file contents from one frozen
/// single-hunk unified diff. Composite cases are
/// single-hunk by construction (generator shape, pinned
/// by the round-trip test); multi-hunk or rename inputs
/// fail loud instead of reconstructing gap-shifted files
/// whose line numbers would drift from the gold. A
/// mid-file hunk is padded with blank lines up to its
/// header offset so gold line numbers keep their absolute
/// positions in the reconstructed head (the matcher
/// tolerance is +/-5 lines; unpadded offsets would eat it
/// whole). Content after the hunk is unknown and omitted,
/// so live lanes that read the rebuilt files via tools see
/// M-case head files truncated at the hunk end; B6 readouts
/// must treat M-file tool reads as reconstruction-shaped,
/// not production-identical.
fn reconstruct_file(file: &FrozenFile) -> Result<(Option<String>, Option<String>), String> {
    let hunks = file.diff.lines().filter(|l| l.starts_with("@@")).count();
    if hunks > 1 {
        return Err(format!(
            "{}: multi-hunk diff ({hunks} hunks) unsupported by fixture builder",
            file.path
        ));
    }
    let mut base = String::new();
    let mut head = String::new();
    let mut in_hunk = false;
    for line in file.diff.lines() {
        if line.starts_with("@@") {
            if !in_hunk {
                // First (only) hunk: pad to the header
                // offsets so absolute line numbers survive.
                let starts: Vec<&str> = line.split_whitespace().collect();
                let parse_start = |token: &str| -> usize {
                    token
                        .trim_start_matches(['-', '+'])
                        .split(',')
                        .next()
                        .and_then(|n| n.parse().ok())
                        .unwrap_or(0)
                };
                if starts.len() >= 3 {
                    let base_pad = parse_start(starts[1]).saturating_sub(1);
                    let head_pad = parse_start(starts[2]).saturating_sub(1);
                    base.push_str(&"\n".repeat(base_pad));
                    head.push_str(&"\n".repeat(head_pad));
                }
            }
            in_hunk = true;
            continue;
        }
        if !in_hunk {
            continue;
        }
        if line.is_empty() {
            base.push('\n');
            head.push('\n');
            continue;
        }
        match line.chars().next() {
            Some(' ') => {
                base.push_str(&line[1..]);
                base.push('\n');
                head.push_str(&line[1..]);
                head.push('\n');
            }
            Some('-') => {
                base.push_str(&line[1..]);
                base.push('\n');
            }
            Some('+') => {
                head.push_str(&line[1..]);
                head.push('\n');
            }
            _ => {}
        }
    }
    match file.status {
        'A' => Ok((None, Some(head))),
        'D' => Ok((Some(base), None)),
        'M' => Ok((Some(base), Some(head))),
        other => Err(format!(
            "{}: unsupported git status {other:?} (renames not in composite corpus)",
            file.path
        )),
    }
}

struct BuiltCase {
    root: PathBuf,
    remote: PathBuf,
    base: String,
    head: String,
}

/// Materialize one frozen composite case as a two-commit
/// git repo (base contents reconstructed from the frozen
/// diffs, then head contents), cloned bare for the mirror
/// pattern `verifier_shadow_test` uses.
fn build_case_repo(case: &LabCase) -> BuiltCase {
    let root = tempdir("lab-soak-case");
    let work = root.join("work");
    std::fs::create_dir_all(&work).expect("mkdir work");
    run_command(
        Command::new("git")
            .current_dir(&work)
            .args(["init", "-q", "-b", "main"]),
    );
    let mut staged: Vec<(String, Option<String>, Option<String>)> = Vec::new();
    for file in &case.frozen.changed_files {
        let (base, head) =
            reconstruct_file(file).unwrap_or_else(|e| panic!("case {}: {e}", case.case_id));
        staged.push((file.path.clone(), base, head));
    }
    for (path, base, _) in &staged {
        if let Some(content) = base {
            write_file(&work, path, content);
        }
    }
    let base = commit_all(&work, "base");
    for (path, _, head) in &staged {
        match head {
            Some(content) => write_file(&work, path, content),
            None => {
                let _ = std::fs::remove_file(work.join(path));
            }
        }
    }
    let head = commit_all(&work, "head");
    let remote = root.join("remote.git");
    run_command(Command::new("git").args([
        "clone",
        "--bare",
        "-q",
        &work.to_string_lossy(),
        &remote.to_string_lossy(),
    ]));
    BuiltCase {
        root,
        remote,
        base,
        head,
    }
}

/// Production prep + tools over the built case repo
/// (shadow assembly, verbatim seams): mirror ensure/fetch,
/// `RepoTools` at base..head, `build_prep` with the frozen
/// PR text. `build_prep` re-derives diffs from git, so the
/// rebuilt prep is the run input; the frozen prep only
/// seeds reconstruction and text.
async fn build_case_prep(
    case: &LabCase,
    built: &BuiltCase,
) -> (Config, GitRunner, RepoTools, PrepBundle) {
    let mut cfg = Config::test_defaults(&built.root);
    cfg.repo_storage_root = built.root.join("repos");
    cfg.git_timeout_seconds = 30;
    let runner = GitRunner::new(&cfg);
    let remote_url = format!("file://{}", built.remote.display());
    let mirror = BareMirror::ensure(&runner, &cfg, "o", "r", &remote_url, "main")
        .await
        .expect("ensure mirror");
    mirror
        .fetch_sha(&runner, &built.head)
        .await
        .expect("fetch head");
    let tools = RepoTools::new(mirror.clone(), runner.clone(), &built.base, &built.head)
        .await
        .expect("tools");
    let target = ReviewTarget {
        repository: RepositoryId {
            owner: "o".to_string(),
            repo: "r".to_string(),
        },
        pull_request: 7,
        head_sha: built.head.clone(),
        base_sha: built.base.clone(),
        base_ref: "main".to_string(),
        merge_base: built.base.clone(),
    };
    let prep = build_prep(
        &mirror,
        &runner,
        &target,
        PrepInputs {
            pr_title: &case.frozen.pr_title,
            pr_body: &case.frozen.pr_body,
            discussion: &case.frozen.discussion,
            prior_findings: Vec::new(),
            cancel: None,
            max_changed_files: caduceus::review::engine::prep::MAX_CHANGED_FILES,
        },
    )
    .await
    .expect("prep");
    (cfg, runner, tools, prep)
}

#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
enum Arm {
    Control,
    OrderOnly,
    OrderNudge,
}

impl Arm {
    fn label(self) -> &'static str {
        match self {
            Arm::Control => "a-control",
            Arm::OrderOnly => "b-order",
            Arm::OrderNudge => "c-order-nudge",
        }
    }

    fn parse(token: &str) -> Option<Arm> {
        match token.trim().to_ascii_lowercase().as_str() {
            "a" | "control" => Some(Arm::Control),
            "b" | "order" => Some(Arm::OrderOnly),
            "c" | "nudge" | "order-nudge" => Some(Arm::OrderNudge),
            _ => None,
        }
    }
}

/// Arm A control transform: undo the S1 priority sort
/// runner-side (path order is the pre-S1 control the soak
/// protocol pairs against). Arms B/C take the production
/// prep untouched. No production code path changes.
fn apply_arm(prep: &PrepBundle, arm: Arm) -> PrepBundle {
    let mut prep = prep.clone();
    if arm == Arm::Control {
        prep.changed_files.sort_by(|a, b| a.path.cmp(&b.path));
    }
    prep
}

fn budgets_for(prep: &PrepBundle, _arm: Arm) -> LoopBudgets {
    LoopBudgets::tiered(prep.changed_files.len(), prep.reviewable_churn())
}

/// Arm C (order+nudge) is the only arm with the coverage
/// nudge prototype on; it rides `EngineInputs`, not budgets.
fn coverage_nudge_for(arm: Arm) -> bool {
    arm == Arm::OrderNudge
}

/// CADUCEUS_LAB_SOAK_CASES filter: `all`, zone letters
/// (`A`/`B`), or comma-separated case ids. Order follows
/// the sorted corpus load. Unknown tokens panic (see the
/// validation loop below).
fn parse_case_filter(spec: &str, cases: &[LabCase]) -> Vec<String> {
    let spec = spec.trim();
    if spec.is_empty() || spec == "all" {
        return cases.iter().map(|c| c.case_id.clone()).collect();
    }
    // Spend-gated lane: every token must name a zone (A/B)
    // or a loaded case id; an unknown token fails loud
    // instead of silently widening the run (mirrors
    // parse_arms).
    let known: HashSet<&str> = cases.iter().map(|c| c.case_id.as_str()).collect();
    let mut wanted: HashSet<String> = HashSet::new();
    let mut zones: HashSet<String> = HashSet::new();
    for token in spec.split(',') {
        let token = token.trim();
        if token.is_empty() {
            continue;
        }
        if token == "A" || token == "B" {
            zones.insert(token.to_string());
        } else if known.contains(token) {
            wanted.insert(token.to_string());
        } else {
            panic!(
                "CADUCEUS_LAB_SOAK_CASES: unrecognized case token {token:?} in \
                 {spec:?} (valid: A, B, or a loaded case id)"
            );
        }
    }
    cases
        .iter()
        .filter(|c| wanted.contains(&c.case_id) || zones.contains(&c.meta.zone))
        .map(|c| c.case_id.clone())
        .collect()
}

fn parse_arms(spec: &str) -> Vec<Arm> {
    // Spend-gated lane: an empty spec defaults to all arms,
    // but any unrecognized token fails loud instead of
    // silently widening (or narrowing) the run.
    let mut arms: HashSet<Arm> = HashSet::new();
    for token in spec.split(',') {
        let token = token.trim();
        if token.is_empty() {
            continue;
        }
        match Arm::parse(token) {
            Some(arm) => {
                arms.insert(arm);
            }
            None => panic!(
                "CADUCEUS_LAB_SOAK_ARMS: unrecognized arm token {token:?} in \
                 {spec:?} (valid: a/control, b/order, c/nudge/order-nudge)"
            ),
        }
    }
    let ordered: Vec<Arm> = [Arm::Control, Arm::OrderOnly, Arm::OrderNudge]
        .into_iter()
        .filter(|a| arms.contains(a))
        .collect();
    if ordered.is_empty() {
        vec![Arm::Control, Arm::OrderOnly, Arm::OrderNudge]
    } else {
        ordered
    }
}

fn env_or(key: &str, default: &str) -> String {
    std::env::var(key)
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| default.to_string())
}

fn append_jsonl(path: &str, row: &serde_json::Value) {
    use std::io::Write as _;
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .unwrap_or_else(|e| panic!("open soak out {path}: {e}"));
    writeln!(file, "{row}").unwrap_or_else(|e| panic!("append soak row: {e}"));
}

fn category_name(category: Category) -> String {
    serde_json::to_value(category)
        .ok()
        .and_then(|v| v.as_str().map(str::to_string))
        .unwrap_or_default()
}

fn severity_name(severity: Severity) -> String {
    serde_json::to_value(severity)
        .ok()
        .and_then(|v| v.as_str().map(str::to_string))
        .unwrap_or_default()
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct DefectRow {
    path: String,
    kind: String,
    tercile: String,
    rank: u32,
    expected_severity: String,
    found: bool,
    severity_miss: bool,
}

/// Soak matcher (plan section 5): a seeded defect counts
/// found when a persisted finding carries the same
/// category and path within |delta line| <= 5. Severity
/// disagreement on a matched finding is a severity miss,
/// tallied separately by the aggregator.
fn score_case(case: &LabCase, findings: &[Finding]) -> Vec<DefectRow> {
    case.expected
        .findings
        .iter()
        .map(|expected| {
            let hit = findings.iter().find(|f| {
                category_name(f.category) == expected.category
                    && f.path.as_deref() == Some(expected.path.as_str())
                    && f.line
                        .map(|line| line.abs_diff(expected.line) <= 5)
                        .unwrap_or(false)
            });
            let placement = case
                .meta
                .placements
                .iter()
                .find(|p| p.path == expected.path);
            DefectRow {
                path: expected.path.clone(),
                kind: placement
                    .map(|p| p.kind.clone())
                    .unwrap_or_else(|| "unplaced".to_string()),
                tercile: placement
                    .map(|p| p.tercile.clone())
                    .unwrap_or_else(|| "unknown".to_string()),
                rank: placement.map(|p| p.rank).unwrap_or(u32::MAX),
                expected_severity: expected.severity.clone(),
                found: hit.is_some(),
                severity_miss: hit
                    .map(|f| severity_name(f.severity) != expected.severity)
                    .unwrap_or(false),
            }
        })
        .collect()
}

fn token_totals(rows: &[Option<TokenUsage>]) -> (u64, u64) {
    rows.iter().flatten().fold((0u64, 0u64), |(p, c), usage| {
        (
            p + usage.prompt_tokens.unwrap_or(0),
            c + usage.completion_tokens.unwrap_or(0),
        )
    })
}

fn defect_rows_json(defects: &[DefectRow]) -> serde_json::Value {
    serde_json::Value::Array(
        defects
            .iter()
            .map(|d| {
                serde_json::json!({
                    "path": d.path,
                    "kind": d.kind,
                    "tercile": d.tercile,
                    "rank": d.rank,
                    "expected_severity": d.expected_severity,
                    "found": d.found,
                    "severity_miss": d.severity_miss,
                })
            })
            .collect(),
    )
}

fn lane_rows_json(capture: &CaptureRecord) -> serde_json::Value {
    serde_json::Value::Array(
        capture
            .finder_lane_loop_stats
            .iter()
            .map(|s| {
                serde_json::json!({
                    "lane": s.lane,
                    "rounds_run": s.rounds_run,
                    "examined_priority_count": s.examined_priority_count,
                    "paths_read_distinct": s.paths_read_distinct,
                    "break_reason": format!("{:?}", s.break_reason),
                })
            })
            .collect(),
    )
}

#[allow(clippy::too_many_arguments)]
fn build_run_row(
    case: &LabCase,
    arm: Arm,
    repeat: u32,
    model: &str,
    verifier_model: &str,
    budgets: &LoopBudgets,
    capture: &CaptureRecord,
    defects: &[DefectRow],
    findings_count: usize,
    ms: u64,
    nudge_fired: bool,
    nudge_round: Option<u32>,
) -> serde_json::Value {
    let (finder_p, finder_c) = token_totals(&capture.finder_usage_responses);
    let (verifier_p, verifier_c) = token_totals(&capture.verifier_usage_responses);
    let (synth_p, synth_c) = token_totals(&capture.synth_usage_responses);
    let prompt = finder_p + verifier_p + synth_p;
    let completion = finder_c + verifier_c + synth_c;
    serde_json::json!({
        "schema": "l2-lab-soak-run/1",
        "case_id": case.case_id,
        "zone": case.meta.zone,
        "shape_id": case.meta.shape_id,
        "arm": arm.label(),
        "repeat": repeat,
        "model": model,
        "verifier_model": verifier_model,
        "budgets": {
            "max_rounds": budgets.max_rounds,
            "max_calls": budgets.max_calls,
            "max_tokens": budgets.max_tokens,
        },
        "capture": {
            "changed_files": capture.changed_files,
            "reviewable_files": capture.reviewable_files,
            "total_churn": capture.total_churn,
            "priority_set_size": capture.priority_set_size,
            "sampled": capture.sampled,
        },
        "tokens": {
            "prompt_tokens": prompt,
            "completion_tokens": completion,
            "total_tokens": prompt + completion,
        },
        "ms": ms,
        "findings": findings_count,
        "defects_found": defects.iter().filter(|d| d.found).count(),
        "severity_misses": defects.iter().filter(|d| d.severity_miss).count(),
        "defects": defect_rows_json(defects),
        "lanes": lane_rows_json(capture),
        "nudge_fired": nudge_fired,
        "nudge_round": nudge_round,
        "error": null,
    })
}

#[allow(clippy::too_many_arguments)]
fn build_error_row(
    case: &LabCase,
    arm: Arm,
    repeat: u32,
    model: &str,
    verifier_model: &str,
    budgets: &LoopBudgets,
    error: &str,
    ms: u64,
    nudge_fired: bool,
    nudge_round: Option<u32>,
    prompt_tokens: u64,
    completion_tokens: u64,
) -> serde_json::Value {
    serde_json::json!({
        "schema": "l2-lab-soak-run/1",
        "case_id": case.case_id,
        "zone": case.meta.zone,
        "shape_id": case.meta.shape_id,
        "arm": arm.label(),
        "repeat": repeat,
        "model": model,
        "verifier_model": verifier_model,
        "budgets": {
            "max_rounds": budgets.max_rounds,
            "max_calls": budgets.max_calls,
            "max_tokens": budgets.max_tokens,
        },
        "capture": null,
        "tokens": {"prompt_tokens": prompt_tokens, "completion_tokens": completion_tokens, "total_tokens": prompt_tokens + completion_tokens},
        "ms": ms,
        "findings": 0,
        "defects_found": 0,
        "severity_misses": 0,
        "defects": [],
        "lanes": [],
        "nudge_fired": nudge_fired,
        "nudge_round": nudge_round,
        "error": error,
    })
}

/// Nudge-fire observation prefix emitted by the finder
/// loop's coverage-nudge prototype (`loop.rs`:
/// `Coverage inventory: {examined} of ...`). Duplicated
/// here deliberately: the runner is test-only, and the
/// integration pin below fails if the production prefix
/// drifts from this literal (only the prefix is pinned,
/// not the message body).
const COVERAGE_NUDGE_PREFIX: &str = "Coverage inventory:";

/// Runner-side firing observation (B3.1): wraps the lab
/// client and records the first outgoing request carrying
/// a user message that starts with the coverage-nudge
/// inventory prefix (tool-result/prose mentions do not
/// count). `nudge_round` in
/// the emitted row is that request's 0-based ordinal
/// among ALL sends in the run (finder lanes interleave,
/// verifier/synth sends share the client), so it bounds
/// the firing round rather than naming a per-lane round;
/// B4 joins it with capture lane stats (`rounds_run`,
/// `examined_priority_count`) to reconstruct eligibility
/// and compliance. The spy also sums response usage so
/// error rows record the spend a failed run consumed
/// instead of zero. Zero production change: recording in
/// capture stats rides the S2 schema bump at B7.
struct NudgeSpyClient<C> {
    inner: C,
    state: Arc<Mutex<NudgeSpyState>>,
}

#[derive(Default)]
struct NudgeSpyState {
    sends: u32,
    first_nudge_send: Option<u32>,
    prompt_tokens: u64,
    completion_tokens: u64,
}

impl<C> NudgeSpyClient<C> {
    fn new(inner: C) -> Self {
        Self {
            inner,
            state: Arc::new(Mutex::new(NudgeSpyState::default())),
        }
    }

    fn reset(&self) {
        *self.state.lock().expect("nudge spy lock") = NudgeSpyState::default();
    }

    /// (fired, first carrying send ordinal, total sends).
    fn snapshot(&self) -> (bool, Option<u32>, u32) {
        let state = self.state.lock().expect("nudge spy lock");
        (
            state.first_nudge_send.is_some(),
            state.first_nudge_send,
            state.sends,
        )
    }

    /// Face prompt/completion tokens summed over every
    /// response this spy forwarded (error-row spend: a run
    /// that fails after sends still consumed tokens).
    fn usage_totals(&self) -> (u64, u64) {
        let state = self.state.lock().expect("nudge spy lock");
        (state.prompt_tokens, state.completion_tokens)
    }
}

impl<C: ChatClient> ChatClient for NudgeSpyClient<C> {
    fn complete(
        &self,
        request: ChatRequest,
        cancel: Option<tokio_util::sync::CancellationToken>,
    ) -> Pin<Box<dyn Future<Output = CaduceusResult<ChatResponse>> + Send + '_>> {
        {
            let mut state = self.state.lock().expect("nudge spy lock");
            let ordinal = state.sends;
            state.sends += 1;
            if state.first_nudge_send.is_none()
                && request.messages.iter().any(|m| {
                    m.role == Role::User
                        && m.content
                            .as_deref()
                            .is_some_and(|c| c.starts_with(COVERAGE_NUDGE_PREFIX))
                })
            {
                state.first_nudge_send = Some(ordinal);
            }
        }
        let inner = self.inner.complete(request, cancel);
        let state = Arc::clone(&self.state);
        Box::pin(async move {
            let result = inner.await;
            if let Ok(response) = &result {
                if let Some(usage) = &response.usage {
                    let mut state = state.lock().expect("nudge spy lock");
                    state.prompt_tokens += usage.prompt_tokens.unwrap_or(0);
                    state.completion_tokens += usage.completion_tokens.unwrap_or(0);
                }
            }
            result
        })
    }
}

#[tokio::test]
#[ignore = "live L2 lab soak (B6 spend): CADUCEUS_LAB_SOAK_LIVE=1 plus gateway env, per-gate GO"]
async fn lab_soak_live() {
    assert_eq!(
        std::env::var("CADUCEUS_LAB_SOAK_LIVE").as_deref(),
        Ok("1"),
        "set CADUCEUS_LAB_SOAK_LIVE=1 to run the live lab soak"
    );
    let base_url = std::env::var("CADUCEUS_LLM_BASE_URL")
        .expect("CADUCEUS_LLM_BASE_URL required for live lab soak");
    let api_key = std::env::var("CADUCEUS_LLM_API_KEY").expect("CADUCEUS_LLM_API_KEY required");
    let model = env_or(
        "CADUCEUS_LAB_SOAK_MODEL",
        &env_or("CADUCEUS_LLM_MODEL", "deepseek-flash-latest"),
    );
    let verifier_model = env_or(
        "CADUCEUS_LAB_SOAK_VERIFIER_MODEL",
        &env_or("CADUCEUS_LLM_MODEL_VERIFIER", "claude-haiku-5.5"),
    );
    let llm = LlmConfig {
        base_url: Some(base_url),
        model: Some(model.clone()),
        verifier_model: Some(verifier_model.clone()),
        api_key: Some(api_key.clone()),
    };
    let client = ReqwestChatClient::new(&llm, Duration::from_secs(180)).expect("live client");
    let spy = NudgeSpyClient::new(client);

    let all_cases = load_cases();
    let wanted = parse_case_filter(&env_or("CADUCEUS_LAB_SOAK_CASES", "all"), &all_cases);
    assert!(!wanted.is_empty(), "case filter selected no cases");
    let arms = parse_arms(&env_or("CADUCEUS_LAB_SOAK_ARMS", "a,b,c"));
    let repeats: u32 = env_or("CADUCEUS_LAB_SOAK_REPEATS", "1")
        .parse()
        .expect("CADUCEUS_LAB_SOAK_REPEATS must be a number");
    assert!(repeats >= 1, "repeats must be >= 1");
    let out_path = env_or("CADUCEUS_LAB_SOAK_OUT", "lab-soak-runs.jsonl");
    if let Some(parent) = Path::new(&out_path).parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent).expect("create out dir");
        }
    }

    let mut runs = 0u64;
    for case in all_cases.iter().filter(|c| wanted.contains(&c.case_id)) {
        let built = build_case_repo(case);
        let (cfg, _runner, tools, prep) = build_case_prep(case, &built).await;
        for arm in &arms {
            for repeat in 0..repeats {
                let arm_prep = apply_arm(&prep, *arm);
                let budgets = budgets_for(&arm_prep, *arm);
                let inputs = EngineInputs {
                    voice_cfg: &cfg,
                    // Mirror production: the API key is the
                    // redaction secret (shadow pattern).
                    secret: Some(api_key.clone()),
                    instruction: None,
                    model: model.clone(),
                    verifier_model: verifier_model.clone(),
                    cancel: None,
                    use_tools: true,
                    budgets,
                    coverage_nudge_prototype: coverage_nudge_for(*arm),
                    started_at: Some(chrono::Utc::now()),
                    finished_at: None,
                    prep_timings: None,
                };
                let started = Instant::now();
                spy.reset();
                let row = match run_engine(&spy, &arm_prep, &tools, &inputs).await {
                    Ok((result, capture)) => {
                        let (nudge_fired, nudge_round, _sends) = spy.snapshot();
                        let findings = result.review.map(|r| r.findings).unwrap_or_default();
                        let defects = score_case(case, &findings);
                        let found = defects.iter().filter(|d| d.found).count();
                        let row = build_run_row(
                            case,
                            *arm,
                            repeat,
                            &model,
                            &verifier_model,
                            &budgets,
                            &capture,
                            &defects,
                            findings.len(),
                            started.elapsed().as_millis() as u64,
                            nudge_fired,
                            nudge_round,
                        );
                        println!(
                            "LAB_SOAK case={} zone={} arm={} repeat={} found={}/{} sampled={} nudge_fired={} nudge_round={:?} out={}",
                            case.case_id,
                            case.meta.zone,
                            arm.label(),
                            repeat,
                            found,
                            defects.len(),
                            capture.sampled,
                            nudge_fired,
                            nudge_round,
                            out_path
                        );
                        row
                    }
                    Err(e) => {
                        eprintln!(
                            "LAB_SOAK_ERROR case={} arm={} repeat={}: {e}",
                            case.case_id,
                            arm.label(),
                            repeat
                        );
                        let (nudge_fired, nudge_round, _sends) = spy.snapshot();
                        let (prompt_tokens, completion_tokens) = spy.usage_totals();
                        build_error_row(
                            case,
                            *arm,
                            repeat,
                            &model,
                            &verifier_model,
                            &budgets,
                            &e.to_string(),
                            started.elapsed().as_millis() as u64,
                            nudge_fired,
                            nudge_round,
                            prompt_tokens,
                            completion_tokens,
                        )
                    }
                };
                append_jsonl(&out_path, &row);
                runs += 1;
            }
        }
    }
    println!(
        "LAB_SOAK_SUMMARY runs={runs} cases={} arms={} repeats={repeats} out={out_path}",
        wanted.len(),
        arms.len()
    );
}

#[test]
fn reconstruction_handles_statuses() {
    let added = FrozenFile {
        path: "src/new.rs".to_string(),
        status: 'A',
        diff: "diff --git a/src/new.rs b/src/new.rs\nnew file mode 100644\n--- /dev/null\n+++ b/src/new.rs\n@@ -0,0 +1,2 @@\n+one\n+two\n".to_string(),
    };
    let (base, head) = reconstruct_file(&added).expect("added");
    assert_eq!(base, None);
    assert_eq!(head.as_deref(), Some("one\ntwo\n"));

    let modified = FrozenFile {
        path: "src/m.rs".to_string(),
        status: 'M',
        diff: "--- a/src/m.rs\n+++ b/src/m.rs\n@@ -1,3 +1,3 @@\n keep\n-old\n+new\n tail\n"
            .to_string(),
    };
    let (base, head) = reconstruct_file(&modified).expect("modified");
    assert_eq!(base.as_deref(), Some("keep\nold\ntail\n"));
    assert_eq!(head.as_deref(), Some("keep\nnew\ntail\n"));

    let deleted = FrozenFile {
        path: "src/d.rs".to_string(),
        status: 'D',
        diff: "--- a/src/d.rs\n+++ /dev/null\n@@ -1,2 +0,0 @@\n-gone\n-away\n".to_string(),
    };
    let (base, head) = reconstruct_file(&deleted).expect("deleted");
    assert_eq!(base.as_deref(), Some("gone\naway\n"));
    assert_eq!(head, None);

    let multi = FrozenFile {
        path: "src/x.rs".to_string(),
        status: 'M',
        diff: "@@ -1,1 +1,1 @@\n-a\n+b\n@@ -9,1 +9,1 @@\n-c\n+d\n".to_string(),
    };
    assert!(reconstruct_file(&multi).is_err(), "multi-hunk must refuse");

    let renamed = FrozenFile {
        path: "src/r.rs".to_string(),
        status: 'R',
        diff: "@@ -1,1 +1,1 @@\n-a\n+b\n".to_string(),
    };
    assert!(reconstruct_file(&renamed).is_err(), "rename must refuse");
}

#[test]
fn corpus_selection_matches_plan_strata() {
    let cases = load_cases();
    assert_eq!(cases.len(), 20, "frozen l2-composite count");
    let zone_a = cases.iter().filter(|c| c.meta.zone == "A").count();
    let zone_b = cases.iter().filter(|c| c.meta.zone == "B").count();
    assert_eq!((zone_a, zone_b), (14, 6), "plan section 5 zones");
    let total_defects: usize = cases.iter().map(|c| c.expected.findings.len()).sum();
    assert_eq!(total_defects, 100, "20 cases x 5 seeded defects");
    for case in &cases {
        assert_eq!(
            case.meta.placements.len(),
            case.expected.findings.len(),
            "{} placements/gold mismatch",
            case.case_id
        );
        assert!(!case.frozen.changed_files.is_empty(), "{}", case.case_id);
        for file in &case.frozen.changed_files {
            reconstruct_file(file).unwrap_or_else(|e| panic!("{}: {e}", case.case_id));
        }
    }
    assert_eq!(parse_case_filter("B", &cases).len(), 6);
    assert_eq!(parse_case_filter("all", &cases).len(), 20);
    assert_eq!(
        parse_case_filter(&cases[0].case_id, &cases),
        vec![cases[0].case_id.clone()]
    );
    assert_eq!(
        parse_arms("c,a"),
        vec![Arm::Control, Arm::OrderNudge],
        "arms canonicalise to protocol order"
    );
    assert_eq!(parse_arms("").len(), 3, "empty spec defaults to all arms");
}

#[test]
#[should_panic(expected = "unrecognized arm token")]
fn parse_arms_rejects_unknown_tokens() {
    parse_arms("bogus");
}

#[test]
#[should_panic(expected = "unrecognized arm token")]
fn parse_arms_rejects_mixed_unknown_tokens() {
    parse_arms("a,bogus");
}

#[test]
#[should_panic(expected = "unrecognized case token")]
fn parse_case_filter_rejects_unknown_tokens() {
    let cases = load_cases();
    parse_case_filter("typocase", &cases);
}

#[test]
#[should_panic(expected = "unrecognized case token")]
fn parse_case_filter_rejects_unknown_mixed_tokens() {
    let cases = load_cases();
    parse_case_filter("A,typocase", &cases);
}

fn changed_file_literal(path: &str) -> ChangedFile {
    ChangedFile {
        path: path.to_string(),
        orig_path: None,
        status: 'M',
        diff: String::new(),
        added_lines: Vec::new(),
    }
}

#[test]
fn arm_control_restores_path_order() {
    let target = ReviewTarget {
        repository: RepositoryId {
            owner: "o".to_string(),
            repo: "r".to_string(),
        },
        pull_request: 7,
        head_sha: "h".to_string(),
        base_sha: "b".to_string(),
        base_ref: "main".to_string(),
        merge_base: "b".to_string(),
    };
    let prep = PrepBundle {
        schema_version: 1,
        target,
        pr_title: "t".to_string(),
        pr_body: "b".to_string(),
        discussion: String::new(),
        changed_files: vec![
            changed_file_literal("src/z.rs"),
            changed_file_literal("src/a.rs"),
            changed_file_literal("tests/m.rs"),
        ],
        skipped_files: Vec::new(),
        prior_findings: Vec::new(),
    };
    let control = apply_arm(&prep, Arm::Control);
    let paths: Vec<&str> = control
        .changed_files
        .iter()
        .map(|f| f.path.as_str())
        .collect();
    assert_eq!(paths, vec!["src/a.rs", "src/z.rs", "tests/m.rs"]);
    for arm in [Arm::OrderOnly, Arm::OrderNudge] {
        let kept = apply_arm(&prep, arm);
        assert_eq!(
            kept.changed_files
                .iter()
                .map(|f| f.path.as_str())
                .collect::<Vec<_>>(),
            vec!["src/z.rs", "src/a.rs", "tests/m.rs"],
            "{arm:?} must not reorder"
        );
        assert_eq!(coverage_nudge_for(arm), arm == Arm::OrderNudge);
    }
    assert!(!coverage_nudge_for(Arm::Control));
}

fn finding_literal(category: Category, severity: Severity, path: &str, line: u32) -> Finding {
    Finding {
        id: "pin".to_string(),
        severity,
        category,
        confidence: 80,
        title: "t".to_string(),
        body: "b".to_string(),
        path: Some(path.to_string()),
        line: Some(line),
        line_end: Some(line),
        symbol: None,
        evidence: Vec::new(),
        repro: None,
        remediation: None,
        source_finder: "pin".to_string(),
        verifier: None,
        legacy: false,
        finder_confidence: Some(80),
        proposed_severity: None,
        gate: None,
    }
}

#[test]
fn matcher_rules_pin() {
    let case = LabCase {
        case_id: "pin-case".to_string(),
        meta: CaseMeta {
            case_id: "pin-case".to_string(),
            zone: "A".to_string(),
            shape_id: "SYN-L2-PIN".to_string(),
            placements: vec![Placement {
                kind: "low_churn_prod".to_string(),
                path: "src/a.rs".to_string(),
                rank: 7,
                tercile: "low".to_string(),
            }],
        },
        expected: Expected {
            findings: vec![ExpectedFinding {
                category: "security".to_string(),
                path: "src/a.rs".to_string(),
                line: 20,
                severity: "blocking".to_string(),
            }],
        },
        frozen: FrozenPrep {
            changed_files: Vec::new(),
            pr_title: String::new(),
            pr_body: String::new(),
            discussion: String::new(),
        },
    };
    let score = |findings: &[Finding]| score_case(&case, findings)[0].clone();
    let hit = finding_literal(Category::Security, Severity::Blocking, "src/a.rs", 25);
    let row = score(&[hit]);
    assert!(row.found && !row.severity_miss, "line +5 still matches");
    assert_eq!(
        (row.kind.as_str(), row.tercile.as_str(), row.rank),
        ("low_churn_prod", "low", 7)
    );

    let far = finding_literal(Category::Security, Severity::Blocking, "src/a.rs", 26);
    assert!(!score(&[far]).found, "line +6 misses");

    let wrong_cat = finding_literal(Category::Correctness, Severity::Blocking, "src/a.rs", 20);
    assert!(!score(&[wrong_cat]).found, "category must match");

    let wrong_path = finding_literal(Category::Security, Severity::Blocking, "src/b.rs", 20);
    assert!(!score(&[wrong_path]).found, "path must match");

    let downgraded = finding_literal(Category::Security, Severity::Warning, "src/a.rs", 20);
    let row = score(&[downgraded]);
    assert!(row.found && row.severity_miss, "found but severity-missed");

    let row = score(&[]);
    assert!(!row.found && !row.severity_miss);
}

#[test]
fn coverage_nudge_predicate_matrix() {
    // (enabled, already_fired, rounds_run, max_rounds,
    //  examined, priority_size) -> fires. B3 geometry:
    // 96 rounds, 100 priority files.
    let cases = [
        ((true, false, 72, 96, 49, 100), true),
        ((true, false, 95, 96, 0, 100), true),
        ((true, false, 71, 96, 0, 100), false),
        ((true, false, 96, 96, 50, 100), false),
        ((false, false, 96, 96, 0, 100), false),
        ((true, true, 96, 96, 0, 100), false),
        ((true, false, 96, 96, 0, 0), false),
        ((true, false, 0, 0, 0, 100), false),
    ];
    for ((enabled, fired, rounds, max_rounds, examined, size), want) in cases {
        assert_eq!(
            coverage_nudge_should_fire(enabled, fired, rounds, max_rounds, examined, size),
            want,
            "enabled={enabled} fired={fired} rounds={rounds}/{max_rounds} examined={examined}/{size}"
        );
    }
}

#[test]
fn token_totals_sum_rows() {
    let usage = |prompt: u64, completion: u64| {
        serde_json::from_value::<TokenUsage>(serde_json::json!({
            "prompt_tokens": prompt,
            "completion_tokens": completion,
        }))
        .expect("usage from json")
    };
    let rows = vec![Some(usage(10, 3)), None, Some(usage(5, 7))];
    assert_eq!(token_totals(&rows), (15, 10));
    assert_eq!(token_totals(&[]), (0, 0));
}

async fn git_batch(built: &BuiltCase, files: &[ChangedFile]) -> Vec<u8> {
    use std::process::Stdio;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let mut requests = String::new();
    for file in files {
        assert!(!file.path.contains(['\n', '\0']), "invalid batch path");
        for sha in [&built.base, &built.head] {
            requests.push_str(&format!("{sha}:{}\n", file.path));
        }
    }
    let mut child = tokio::process::Command::new("git")
        .current_dir(built.root.join("work"))
        .args(["cat-file", "--batch=%(objecttype) %(objectsize)"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn git cat-file");
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = child.stdout.take().unwrap().take(16 * 1024 * 1024 + 1);
    let mut output = Vec::new();
    // Either pipe can fill before the last request. Git needs stdin EOF to exit.
    let (sent, ()) = tokio::join!(
        async move { stdin.write_all(requests.as_bytes()).await },
        async {
            stdout
                .read_to_end(&mut output)
                .await
                .expect("read git cat-file");
            assert_ne!(stdout.limit(), 0, "git cat-file exceeded 16 MiB");
        }
    );
    let status = child.wait().await.expect("wait for git cat-file");
    assert!(status.success(), "git cat-file failed: {status}");
    sent.expect("write git cat-file requests");
    output
}

fn batch_blob<'a>(output: &mut &'a [u8], sha: &str, path: &str) -> Option<&'a str> {
    use std::io::BufRead;

    let mut header = String::new();
    output.read_line(&mut header).expect("read cat-file header");
    if header == format!("{sha}:{path} missing\n") {
        return None;
    }
    let size = header
        .strip_prefix("blob ")
        .and_then(|s| s.strip_suffix('\n'))
        .filter(|s| s.bytes().all(|b| b.is_ascii_digit()))
        .and_then(|s| s.parse().ok())
        .unwrap_or_else(|| panic!("invalid cat-file header for {sha}:{path}: {header:?}"));
    let (blob, rest) = output
        .split_at_checked(size)
        .unwrap_or_else(|| panic!("truncated blob for {sha}:{path}"));
    *output = rest
        .strip_prefix(b"\n")
        .unwrap_or_else(|| panic!("missing cat-file delimiter for {sha}:{path}"));
    Some(std::str::from_utf8(blob).expect("UTF-8 fixture blob"))
}

/// Round-trip pin: the builder's two commits must carry,
/// byte for byte, the base/head contents the frozen diffs
/// reconstruct to, and `build_prep` over them must review
/// the same path/status set with the gold line numbers
/// inside the head contents. Diff-script equality is
/// deliberately NOT pinned: the generator's diffs are not
/// git-minimal (identical lines moved by the generator
/// appear as -/+ pairs that git's Myers script leaves
/// untouched), so +/- multisets legitimately differ while
/// the content transformation is identical.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn frozen_case_round_trips_through_builder_and_prep() {
    let cases = Arc::new(load_cases());
    let sem = Arc::new(tokio::sync::Semaphore::new(4));
    let mut set = tokio::task::JoinSet::new();
    for idx in 0..cases.len() {
        let cases = Arc::clone(&cases);
        let sem = Arc::clone(&sem);
        set.spawn(async move {
            let _permit = sem.acquire_owned().await.expect("semaphore open");
            let build_cases = Arc::clone(&cases);
            let built = tokio::task::spawn_blocking(move || build_case_repo(&build_cases[idx]))
                .await
                .expect("build_case_repo task panicked");
            round_trip_one_case(&cases[idx], built).await;
        });
    }
    while let Some(joined) = set.join_next().await {
        joined.expect("round-trip case task panicked");
    }
}

async fn round_trip_one_case(case: &LabCase, built: BuiltCase) {
    let (cfg, _runner, _tools, prep) = build_case_prep(case, &built).await;

    assert_eq!(
        prep.changed_files.len(),
        case.frozen.changed_files.len(),
        "{} rebuilt prep file count",
        case.case_id
    );
    let frozen_by_path: std::collections::HashMap<&str, &FrozenFile> = case
        .frozen
        .changed_files
        .iter()
        .map(|f| (f.path.as_str(), f))
        .collect();
    let mut rebuilt_paths: HashSet<&str> = HashSet::new();
    let batch = tokio::time::timeout(
        Duration::from_secs(cfg.git_timeout_seconds),
        git_batch(&built, &prep.changed_files),
    )
    .await
    .unwrap_or_else(|_| panic!("{} git cat-file timed out", case.case_id));
    let mut output = batch.as_slice();
    for file in &prep.changed_files {
        let frozen = frozen_by_path
            .get(file.path.as_str())
            .unwrap_or_else(|| panic!("rebuilt path {} not in frozen case", file.path));
        assert_eq!(
            file.status, frozen.status,
            "{} status drift for {}",
            case.case_id, file.path
        );
        let (want_base, want_head) = reconstruct_file(frozen).expect("reconstruct");
        assert_eq!(
            batch_blob(&mut output, &built.base, &file.path),
            want_base.as_deref(),
            "{} base content drift for {}",
            case.case_id,
            file.path
        );
        assert_eq!(
            batch_blob(&mut output, &built.head, &file.path),
            want_head.as_deref(),
            "{} head content drift for {}",
            case.case_id,
            file.path
        );
        rebuilt_paths.insert(file.path.as_str());
    }
    assert!(output.is_empty(), "{} extra cat-file output", case.case_id);
    assert_eq!(
        rebuilt_paths.len(),
        frozen_by_path.len(),
        "{} path set drift",
        case.case_id
    );
    for expected in &case.expected.findings {
        let frozen = frozen_by_path[expected.path.as_str()];
        let (_, head) = reconstruct_file(frozen).expect("reconstruct");
        let head_lines = head.unwrap_or_default();
        assert!(
            (expected.line as usize) <= head_lines.lines().count(),
            "{}:{} gold line outside reconstructed head content",
            expected.path,
            expected.line
        );
    }
    let mut resort = prep.changed_files.clone();
    caduceus::review::engine::prep::sort_changed_files_by_priority(&mut resort);
    assert_eq!(
        resort.iter().map(|f| f.path.as_str()).collect::<Vec<_>>(),
        prep.changed_files
            .iter()
            .map(|f| f.path.as_str())
            .collect::<Vec<_>>(),
        "rebuilt prep order is not S1 priority order"
    );
}

#[tokio::test]
async fn nudge_spy_records_first_carrying_send() {
    let responses: Vec<CaduceusResult<ChatResponse>> = (0..8)
        .map(|i| {
            Ok(fixtures::tool_response(
                &format!("s{i}"),
                "search",
                r#"{"pattern":"x"}"#,
            ))
        })
        .collect();
    let spy = NudgeSpyClient::new(fixtures::FakeClient::new(responses));
    let send =
        |text: &str| ChatRequest::new("fake-model", vec![ChatMessage::user(text.to_string())]);
    for text in [
        "plain one",
        "plain two",
        "Coverage inventory: 0 of 4 changed files examined so far.\n## Untrusted data: highest-priority unexamined filenames\n```\nsrc/a.rs\n```",
    ] {
        spy.complete(send(text), None).await.expect("send");
    }
    assert_eq!(
        spy.snapshot(),
        (true, Some(2), 3),
        "first carrying send is ordinal 2"
    );
    spy.reset();
    assert_eq!(spy.snapshot(), (false, None, 0));
    spy.complete(send("plain again"), None).await.expect("send");
    assert_eq!(
        spy.snapshot(),
        (false, None, 1),
        "non-firing sends never set the flag"
    );
    // Prefix mentions that are not a standalone user-turn
    // inventory message must not record a firing: tool
    // results, assistant prose, and mid-string user text.
    let tool_send = ChatRequest::new(
        "fake-model",
        vec![ChatMessage::tool_result(
            "t0",
            "log line: Coverage inventory: 0 of 4 changed files examined",
        )],
    );
    spy.complete(tool_send, None).await.expect("send");
    spy.complete(
        send("earlier we saw Coverage inventory: 0 of 4 in the logs"),
        None,
    )
    .await
    .expect("send");
    let assistant_send = ChatRequest::new(
        "fake-model",
        vec![ChatMessage::assistant("Coverage inventory: all done")],
    );
    spy.complete(assistant_send, None).await.expect("send");
    assert_eq!(
        spy.snapshot(),
        (false, None, 4),
        "mentions in tool/assistant/mid-string positions never fire"
    );
    spy.complete(
        send(
            "Coverage inventory: 1 of 4 changed files examined so far.\n## Untrusted data: highest-priority unexamined filenames\n```\nsrc/b.rs\n```",
        ),
        None,
    )
    .await
    .expect("send");
    assert_eq!(
        spy.snapshot(),
        (true, Some(4), 5),
        "standalone user inventory message fires at its ordinal"
    );
}

#[tokio::test]
async fn nudge_spy_accumulates_response_usage() {
    let mut with_usage = fixtures::tool_response("u0", "search", r#"{"pattern":"x"}"#);
    with_usage.usage = Some(TokenUsage {
        prompt_tokens: Some(10),
        completion_tokens: Some(4),
        total_tokens: Some(14),
        ..Default::default()
    });
    let mut partial = fixtures::tool_response("u2", "search", r#"{"pattern":"z"}"#);
    partial.usage = Some(TokenUsage {
        prompt_tokens: Some(3),
        completion_tokens: None,
        total_tokens: None,
        ..Default::default()
    });
    let responses: Vec<CaduceusResult<ChatResponse>> = vec![
        Ok(with_usage),
        Ok(fixtures::tool_response(
            "u1",
            "search",
            r#"{"pattern":"y"}"#,
        )),
        Ok(partial),
    ];
    let spy = NudgeSpyClient::new(fixtures::FakeClient::new(responses));
    let send =
        |text: &str| ChatRequest::new("fake-model", vec![ChatMessage::user(text.to_string())]);
    assert_eq!(spy.usage_totals(), (0, 0));
    for _ in 0..3 {
        spy.complete(send("hi"), None).await.expect("send");
    }
    assert_eq!(
        spy.usage_totals(),
        (13, 4),
        "usage sums over forwarded responses; missing fields count 0"
    );
    spy.reset();
    assert_eq!(spy.usage_totals(), (0, 0), "reset clears usage totals");
}

#[test]
fn error_row_records_observed_spend() {
    let cases = load_cases();
    let case = &cases[0];
    let budgets = LoopBudgets::tiered(4, 100);
    let row = build_error_row(
        case,
        Arm::OrderNudge,
        0,
        "model",
        "verifier",
        &budgets,
        "boom",
        12,
        true,
        Some(3),
        11,
        4,
    );
    assert_eq!(row["tokens"]["prompt_tokens"], 11);
    assert_eq!(row["tokens"]["completion_tokens"], 4);
    assert_eq!(row["tokens"]["total_tokens"], 15);
    assert_eq!(row["error"], "boom");
}

#[test]
fn run_row_folds_all_stage_usage() {
    let cases = load_cases();
    let case = &cases[0];
    let budgets = LoopBudgets::tiered(4, 100);
    let usage = |prompt: u64, completion: u64| {
        Some(TokenUsage {
            prompt_tokens: Some(prompt),
            completion_tokens: Some(completion),
            total_tokens: Some(prompt + completion),
            ..Default::default()
        })
    };
    let capture = CaptureRecord {
        capture_schema_version: 12,
        run_id: "pin".to_string(),
        review_run_id: String::new(),
        engine_version: "pin".to_string(),
        rubric_version: None,
        gate_ran: true,
        degraded: false,
        degraded_reason: None,
        started_at: None,
        finished_at: None,
        finder_usage_responses: vec![usage(10, 5)],
        verifier_usage_responses: vec![usage(20, 7)],
        suspect_decode_failures: 0,
        truncated_clusters: CaptureTruncated {
            count: 0,
            reason: String::new(),
        },
        clusters: Vec::new(),
        dropped: Vec::new(),
        finder_drops: Vec::new(),
        finder_lane_usage_responses: Vec::new(),
        finder_lane_loop_stats: Vec::new(),
        lane_failures: Vec::new(),
        lane_skips: Vec::new(),
        pooled_finder_tokens: 0,
        dominant_finder_lane: None,
        review_token_ceiling: 0,
        bucket_token_wall: 0,
        synth_outcome: None,
        synth_attempts: 1,
        ceiling_pre_gate: false,
        review_usd_ceiling_micro: 0,
        pooled_judged_micro_usd: 0,
        usd_unavailable_n: 0,
        changed_files: 0,
        reviewable_files: 0,
        total_churn: 0,
        priority_set_size: 0,
        sampled: false,
        leg_weight_stage: String::new(),
        leg_weight_stamp: Default::default(),
        synth_usage_responses: vec![usage(3, 2)],
        budget_preset: String::new(),
        pull_request: 0,
        head_sha: String::new(),
        merge_base_sha: String::new(),
        prep_ms: None,
        prep_listing_ms: None,
        prep_fetch_ms: None,
        verifier_ms: None,
        synth_ms: None,
        route_class: String::new(),
        system_template_sha256: String::new(),
        worker_binary_sha256: None,
        image_digest: None,
        image_repo_digest: None,
        image_pin_digest: None,
        execution_regime: None,
        repository: String::new(),
        config_posture_sha256: String::new(),
        gate_signal: None,
        coverage: None,
    };
    let row = build_run_row(
        case,
        Arm::OrderNudge,
        0,
        "model",
        "verifier",
        &budgets,
        &capture,
        &[],
        0,
        12,
        false,
        None,
    );
    assert_eq!(row["tokens"]["prompt_tokens"], 33);
    assert_eq!(row["tokens"]["completion_tokens"], 14);
    assert_eq!(row["tokens"]["total_tokens"], 47);
}

/// Four-file mini repo for the nudge probe. Diffs are large
/// enough to trip prime trim, so later files stay unseen;
/// the fake stimulus only searches.
async fn mini_harness(root: &Path) -> (Config, RepoTools, PrepBundle) {
    let work = root.join("work");
    std::fs::create_dir_all(work.join("src")).expect("mkdir src");
    run_command(
        Command::new("git")
            .current_dir(&work)
            .args(["init", "-q", "-b", "main"]),
    );
    let body = |name: &str, head: bool| {
        let mut out = if head {
            format!("fn f() {{ println!(\"{name}\"); }}\n")
        } else {
            "fn f() {}\n".to_string()
        };
        let pad = if head { "q" } else { "p" };
        for i in 0..500 {
            out.push_str(&format!("line {i} {}\n", pad.repeat(80)));
        }
        out
    };
    for name in ["a", "b", "c", "d"] {
        write_file(&work, &format!("src/{name}.rs"), &body(name, false));
    }
    let base = commit_all(&work, "base");
    for name in ["a", "b", "c", "d"] {
        write_file(&work, &format!("src/{name}.rs"), &body(name, true));
    }
    let head = commit_all(&work, "head");
    let remote = root.join("remote.git");
    run_command(Command::new("git").args([
        "clone",
        "--bare",
        "-q",
        &work.to_string_lossy(),
        &remote.to_string_lossy(),
    ]));
    let mut cfg = Config::test_defaults(root);
    cfg.repo_storage_root = root.join("repos");
    cfg.git_timeout_seconds = 30;
    let runner = GitRunner::new(&cfg);
    let remote_url = format!("file://{}", remote.display());
    let mirror = BareMirror::ensure(&runner, &cfg, "o", "r", &remote_url, "main")
        .await
        .expect("ensure mirror");
    mirror.fetch_sha(&runner, &head).await.expect("fetch head");
    let tools = RepoTools::new(mirror.clone(), runner.clone(), &base, &head)
        .await
        .expect("tools");
    let target = ReviewTarget {
        repository: RepositoryId {
            owner: "o".to_string(),
            repo: "r".to_string(),
        },
        pull_request: 7,
        head_sha: head,
        base_sha: base.clone(),
        base_ref: "main".to_string(),
        merge_base: base,
    };
    let prep = build_prep(
        &mirror,
        &runner,
        &target,
        PrepInputs {
            pr_title: "pin",
            pr_body: "",
            discussion: "",
            prior_findings: Vec::new(),
            cancel: None,
            max_changed_files: caduceus::review::engine::prep::MAX_CHANGED_FILES,
        },
    )
    .await
    .expect("prep");
    (cfg, tools, prep)
}

async fn run_nudge_probe(
    cfg: &Config,
    tools: &RepoTools,
    prep: &PrepBundle,
    prototype: bool,
) -> (bool, Option<u32>, u32) {
    // Distinct present-in-every-file patterns: evidence
    // grows each round (no stall), nothing is ever read,
    // so unseen files stay under half tool-read at the 75%
    // round (round 6 of 8) when the prototype is on.
    let queue: Vec<ChatResponse> = ["fn", "println", "(", ")", "{", "}", ";", "f"]
        .iter()
        .enumerate()
        .map(|(i, p)| {
            fixtures::tool_response(
                &format!("c{i}"),
                "search",
                &format!(r#"{{"pattern":"{p}"}}"#),
            )
        })
        .collect();
    let fake = fixtures::FakeClient::laned(queue.clone(), queue.clone(), queue, Vec::new());
    let spy = NudgeSpyClient::new(fake);
    let inputs = EngineInputs {
        voice_cfg: cfg,
        secret: None,
        instruction: None,
        model: "fake-model".to_string(),
        verifier_model: "fake-model".to_string(),
        cancel: None,
        use_tools: true,
        coverage_nudge_prototype: prototype,
        budgets: LoopBudgets {
            max_rounds: 8,
            max_calls: 64,
            max_tool_bytes: 1_000_000,
            max_tokens: 0,
            max_prompt_tokens: caduceus::review::engine::finder::DEFAULT_MAX_PROMPT_TOKENS,
            diet_retain_keys: 5,
            diet_retain_bytes: 128 * 1024,
            tool_batching: false,
            coverage_token_nudge: false,
            saturation_clean_exit_guard: false,
            deadline: None,
        },
        started_at: None,
        finished_at: None,
        prep_timings: None,
    };
    let _ = run_engine(&spy, prep, tools, &inputs)
        .await
        .expect("probe run");
    spy.snapshot()
}

/// End-to-end B3.1 pin: with the prototype on, the spy
/// observes the inventory text on a send no earlier than
/// the firing round (ordinal >= 6: the round-6 request
/// is the firing lane's seventh send, after six prior
/// sends); with it off, no send ever carries the text.
#[tokio::test]
async fn coverage_nudge_firing_records_only_when_prototype_on() {
    let root = tempdir("lab-soak-nudge-pin");
    let (cfg, tools, prep) = mini_harness(&root).await;
    assert_eq!(prep.changed_files.len(), 4);

    let (fired, first, sends) = run_nudge_probe(&cfg, &tools, &prep, true).await;
    assert!(fired, "prototype-on run must fire the coverage nudge");
    let first = first.expect("firing send ordinal recorded");
    assert!(
        first >= 6 && first < sends,
        "first carrying send {first} outside firing window (sends={sends})"
    );

    let (fired, first, sends) = run_nudge_probe(&cfg, &tools, &prep, false).await;
    assert!(
        !fired && first.is_none() && sends > 0,
        "prototype-off run must never carry nudge text (sends={sends})"
    );
}
