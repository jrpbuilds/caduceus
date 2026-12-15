//! Single-finder prompt, candidate decode, and evidence
//! resolution (Phase 1 §1.4; loop form in §1.5).
//!
//! Trust zones: the system message is trusted (core pack finder
//! markdown, schema section after the packs). Everything from
//! the prep bundle is untrusted data — fenced, fence-escaped,
//! scrubbed, and secret-redacted at egress. Candidate evidence
//! is pointers only; snippets are minted daemon-side from
//! tool-served lines, so the model can never inject snippet
//! text. Findings with no resolvable evidence are dropped and
//! counted (spec: "Prompt & candidate contract").

use serde::Deserialize;
use tokio_util::sync::CancellationToken;

use super::dedupe::{severity_rank, MAX_FINDINGS_PER_RUN};
use super::prep::PrepBundle;
use super::synth::truncate_bytes;
use super::tools::RepoTools;
use crate::github::client::voice::{check_voice_or_error, VoiceChannel};
use crate::infra::config::Config;
use crate::infra::error::{CaduceusError, CaduceusResult};
use crate::llm::client::{redact_secret_value, ChatClient};
use crate::llm::types::{ChatMessage, ChatRequest, ChatResponse, ResponseFormat};
use crate::review::packs::CORE_PACK;
use crate::review::{
    finding_fingerprint, Category, Evidence, FindingV2, Repro, ReproKind, Severity,
    MAX_FINDING_BODY_BYTES, MAX_FINDING_REMEDIATION_BYTES, MAX_FINDING_TITLE_BYTES,
};

/// Hard prompt budget; tail file sections drop first.
pub const MAX_PROMPT_BYTES: usize = 2 * 1024 * 1024;
/// Title/body/discussion block caps inside the prompt.
const MAX_META_BLOCK_BYTES: usize = 64 * 1024;
/// Persisted evidence snippet cap (chars, ellipsis included).
const MAX_SNIPPET_CHARS: usize = 2048;
/// Bounded repair-feedback summary fed back on retry.
const MAX_REPAIR_NOTE_BYTES: usize = 2048;

/// Drop-reason labels (histogram keys in the summary).
pub const DROP_INVALID: &str = "invalid_candidate";
pub const DROP_UNRESOLVED: &str = "unresolved_evidence";
pub const DROP_VOICE: &str = "voice_rejected";
pub const DROP_OVER_CAP: &str = "over_cap";

/// One dropped candidate, counted by reason.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CapturedDrop {
    pub reason: &'static str,
    pub label: String,
}

/// A validated candidate as captured pre-gate (B8): the finding
/// plus how it was derived. The Phase 2 gate consumes this
/// record, not a bare finding list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CandidateCapture {
    pub finding: FindingV2,
    /// Severity the finder proposed, before any downgrade.
    pub proposed_severity: Severity,
    /// Finder-reported confidence (Phase 1 has no gate).
    pub finder_confidence: u8,
    pub evidence_resolved: bool,
    /// True when style/docs blocking was downgraded to warning.
    pub downgraded: bool,
}

/// Everything one finder pass produced, before dedupe.
#[derive(Clone, Debug)]
pub struct FinderOutcome {
    pub captures: Vec<CandidateCapture>,
    pub drops: Vec<CapturedDrop>,
    /// Per-call usage, aggregated by the caller (M11).
    pub usage_responses: Vec<Option<crate::review::TokenUsage>>,
    /// Model that actually answered (response-reported).
    pub model_used: String,
    pub tool_calls: u32,
    /// Loop degradation note (Phase 1.5); `None` on clean runs.
    pub degraded: Option<String>,
}

impl FinderOutcome {
    /// Drop-reason histogram, sorted by reason for determinism.
    pub fn drop_histogram(&self) -> Vec<(String, u64)> {
        let mut counts: Vec<(String, u64)> = Vec::new();
        for drop in &self.drops {
            match counts.iter_mut().find(|(r, _)| r == drop.reason) {
                Some((_, n)) => *n += 1,
                None => counts.push((drop.reason.to_string(), 1)),
            }
        }
        counts.sort_by(|a, b| a.0.cmp(&b.0));
        counts
    }

    pub fn findings(&self) -> Vec<FindingV2> {
        self.captures.iter().map(|c| c.finding.clone()).collect()
    }
}

/// Inputs beyond the prep bundle and client.
#[derive(Clone, Debug)]
pub struct FinderInputs<'a> {
    /// Voice configuration for per-finding checks (M8).
    pub voice_cfg: &'a Config,
    /// LLM API key value for egress redaction, if any.
    pub secret: Option<String>,
    pub cancel: Option<CancellationToken>,
}

// ---------------------------------------------------------------------------
// Wire candidate shape (lenient outer, strict per-candidate)
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CandidateDoc {
    findings: Vec<Candidate>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Candidate {
    severity: Severity,
    category: Category,
    confidence: u8,
    title: String,
    #[serde(default)]
    body: String,
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    line: Option<u32>,
    #[serde(default)]
    line_end: Option<u32>,
    #[serde(default)]
    symbol: Option<String>,
    #[serde(default)]
    evidence: Vec<CandidateRef>,
    #[serde(default)]
    repro: Option<CandidateRepro>,
    #[serde(default)]
    remediation: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CandidateRef {
    path: String,
    line_start: u32,
    #[serde(default)]
    line_end: Option<u32>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CandidateRepro {
    kind: String,
    #[serde(default)]
    detail: String,
}

fn repro_kind(kind: &str) -> Option<ReproKind> {
    match kind {
        "test" => Some(ReproKind::Test),
        "command" => Some(ReproKind::Command),
        "scenario" => Some(ReproKind::Scenario),
        "none" => Some(ReproKind::None),
        _ => None,
    }
}

/// Strip an optional markdown fence, then parse the candidate
/// document. Errors are short strings safe to feed back.
pub(crate) fn parse_candidates(content: &str) -> Result<Vec<Candidate>, String> {
    let trimmed = content.trim();
    let unfenced = match trimmed.strip_prefix("```") {
        Some(rest) => {
            let body = rest.strip_prefix("json").unwrap_or(rest);
            body.strip_suffix("```").unwrap_or(body).trim()
        }
        None => trimmed,
    };
    let doc: CandidateDoc = serde_json::from_str(unfenced)
        .map_err(|e| truncate_bytes(&format!("invalid findings JSON: {e}"), 512))?;
    Ok(doc.findings)
}

const SCHEMA_SECTION: &str = "\n\n## Output schema (trusted)\n\
Reply with exactly one JSON object and nothing else:\n\
{\"findings\": [{\"severity\": \"blocking\"|\"warning\"|\"suggestion\", \
\"category\": \"correctness\"|\"security\"|\"performance\"|\"api_compat\"|\"tests\"|\"docs\"|\"style\"|\"other\", \
\"confidence\": 0-100, \"title\": string, \"body\": string, \
\"path\": string|null, \"line\": number|null, \"line_end\": number|null, \
\"symbol\": string|null, \
\"evidence\": [{\"path\": string, \"line_start\": number, \"line_end\": number|null}], \
\"repro\": {\"kind\": \"test\"|\"command\"|\"scenario\"|\"none\", \"detail\": string}|null, \
\"remediation\": string|null}]}\n\
Evidence entries are pointers only (path + line range inside the diff); \
never invent snippet text.";

fn untrusted_block(heading: &str, body: &str, secret: Option<&str>) -> String {
    let redacted = redact_secret_value(body, secret);
    let scrubbed = crate::infra::error::scrub(&redacted);
    let fenced = crate::worker::prompt::sanitise_fences(&scrubbed);
    format!("## Untrusted data: {heading}\n```\n{fenced}\n```")
}

/// Build the two finder messages. File sections for deletions
/// sort after additions/modifications and drop from the tail
/// first when the prompt budget binds (M14).
pub fn build_messages(prep: &PrepBundle, secret: Option<&str>) -> Vec<ChatMessage> {
    let system = format!("{}{SCHEMA_SECTION}", CORE_PACK.finder_markdown);

    let mut sections: Vec<String> = Vec::new();
    sections.push(untrusted_block(
        "pull request title",
        &truncate_bytes(&prep.pr_title, MAX_META_BLOCK_BYTES),
        secret,
    ));
    if !prep.pr_body.trim().is_empty() {
        sections.push(untrusted_block(
            "pull request body",
            &truncate_bytes(&prep.pr_body, MAX_META_BLOCK_BYTES),
            secret,
        ));
    }
    if !prep.discussion.trim().is_empty() {
        // Tail-sampled at prep time; cap defensively here too.
        let tail = truncate_bytes(&prep.discussion, MAX_META_BLOCK_BYTES);
        sections.push(untrusted_block("discussion (tail)", &tail, secret));
    }
    if !prep.prior_findings.is_empty() {
        let mut lines = String::new();
        for prior in prep.prior_findings.iter().take(100) {
            lines.push_str(&format!(
                "- {} {} {}: {}\n",
                prior.id,
                match prior.severity {
                    Severity::Blocking => "blocking",
                    Severity::Warning => "warning",
                    Severity::Suggestion => "suggestion",
                },
                prior.path.as_deref().unwrap_or("—"),
                truncate_bytes(&prior.title, 256),
            ));
        }
        sections.push(untrusted_block(
            "prior findings (do not re-report settled items)",
            &lines,
            secret,
        ));
    }
    if !prep.skipped_files.is_empty() {
        sections.push(untrusted_block(
            "skipped files manifest",
            &prep.skip_manifest(),
            secret,
        ));
    }

    // Additions/modifications first; deletions last (tail-drop).
    let mut files: Vec<&super::prep::ChangedFile> = prep.changed_files.iter().collect();
    files.sort_by_key(|f| u8::from(f.status == 'D'));

    let mut user = sections.join("\n\n");
    let mut omitted = 0usize;
    for file in files {
        let block = untrusted_block(
            &format!("diff for {} ({})", file.path, file.status),
            &file.diff,
            secret,
        );
        if user.len() + block.len() + 64 > MAX_PROMPT_BYTES {
            omitted += 1;
            continue;
        }
        user.push_str("\n\n");
        user.push_str(&block);
    }
    if omitted > 0 {
        user.push_str(&format!(
            "\n\n[{omitted} file section(s) omitted to fit the prompt budget.]"
        ));
    }

    vec![ChatMessage::system(system), ChatMessage::user(user)]
}

fn candidate_schema() -> serde_json::Value {
    serde_json::json!({
        "type": "object",
        "properties": {
            "findings": {
                "type": "array",
                "items": {
                    "type": "object",
                    "properties": {
                        "severity": {"type": "string", "enum": ["blocking", "warning", "suggestion"]},
                        "category": {"type": "string", "enum": ["correctness", "security", "performance", "api_compat", "tests", "docs", "style", "other"]},
                        "confidence": {"type": "integer", "minimum": 0, "maximum": 100},
                        "title": {"type": "string"},
                        "body": {"type": "string"},
                        "path": {"type": ["string", "null"]},
                        "line": {"type": ["integer", "null"], "minimum": 1},
                        "line_end": {"type": ["integer", "null"], "minimum": 1},
                        "symbol": {"type": ["string", "null"]},
                        "evidence": {"type": "array", "items": {
                            "type": "object",
                            "properties": {
                                "path": {"type": "string"},
                                "line_start": {"type": "integer", "minimum": 1},
                                "line_end": {"type": ["integer", "null"], "minimum": 1}
                            },
                            "required": ["path", "line_start"],
                            "additionalProperties": false
                        }},
                        "repro": {"type": ["object", "null"], "properties": {
                            "kind": {"type": "string", "enum": ["test", "command", "scenario", "none"]},
                            "detail": {"type": "string"}
                        }, "required": ["kind"], "additionalProperties": false},
                        "remediation": {"type": ["string", "null"]}
                    },
                    "required": ["severity", "category", "confidence", "title", "body", "evidence"],
                    "additionalProperties": false
                }
            }
        },
        "required": ["findings"],
        "additionalProperties": false
    })
}

pub(crate) fn strict_response_format() -> ResponseFormat {
    ResponseFormat::JsonSchemaStrict {
        name: "caduceus_findings".to_string(),
        schema: candidate_schema(),
    }
}

fn finder_request(model: &str, messages: Vec<ChatMessage>) -> ChatRequest {
    let mut request = ChatRequest::new(model, messages);
    request.response_format = Some(strict_response_format());
    request
}

fn snippet_from_lines(lines: &[String]) -> String {
    let joined = lines.join("\n");
    let clipped: String = joined.chars().take(MAX_SNIPPET_CHARS).collect();
    if joined.chars().count() > MAX_SNIPPET_CHARS {
        format!(
            "{}…",
            clipped
                .chars()
                .take(MAX_SNIPPET_CHARS - 1)
                .collect::<String>()
        )
    } else {
        clipped
    }
}

async fn resolve_span(
    tools: &RepoTools,
    path: &str,
    start: u32,
    end: u32,
) -> Option<(Evidence, String)> {
    RepoTools::validate_path(path).ok()?;
    let (lines, _total) = tools.read_lines(path, start, end).await.ok()?;
    if lines.is_empty() {
        return None;
    }
    let snippet = snippet_from_lines(&lines);
    let actual_end = start + lines.len() as u32 - 1;
    let evidence = Evidence {
        path: path.to_string(),
        line_start: start,
        line_end: actual_end,
        snippet: snippet.clone(),
    };
    Some((evidence, snippet))
}

/// Resolve decoded candidates into captures. Pure over the
/// mirror: every snippet is tool-served text.
pub(crate) async fn resolve_candidates(
    candidates: Vec<Candidate>,
    tools: &RepoTools,
    voice_cfg: &Config,
) -> (Vec<CandidateCapture>, Vec<CapturedDrop>) {
    let mut captures: Vec<CandidateCapture> = Vec::new();
    let mut drops: Vec<CapturedDrop> = Vec::new();

    for cand in candidates {
        let label = truncate_bytes(cand.title.trim(), 80);
        if label.is_empty() {
            drops.push(CapturedDrop {
                reason: DROP_INVALID,
                label: "(empty title)".to_string(),
            });
            continue;
        }
        if cand.confidence > 100 {
            drops.push(CapturedDrop {
                reason: DROP_INVALID,
                label,
            });
            continue;
        }
        let repro = match &cand.repro {
            Some(r) if r.kind != "none" => match repro_kind(&r.kind) {
                Some(kind) => Some(Repro {
                    kind,
                    detail: r.detail.clone(),
                }),
                None => {
                    drops.push(CapturedDrop {
                        reason: DROP_INVALID,
                        label,
                    });
                    continue;
                }
            },
            _ => None,
        };

        // Primary span: candidate path+line, else evidence refs.
        let mut spans: Vec<(String, u32, u32)> = Vec::new();
        if let (Some(path), Some(line)) = (&cand.path, cand.line) {
            spans.push((path.clone(), line, cand.line_end.unwrap_or(line)));
        }
        for ev in &cand.evidence {
            spans.push((
                ev.path.clone(),
                ev.line_start,
                ev.line_end.unwrap_or(ev.line_start),
            ));
        }
        let mut resolved: Option<(Evidence, String)> = None;
        for (path, start, end) in &spans {
            if let Some(res) = resolve_span(tools, path, *start, *end).await {
                resolved = Some(res);
                break;
            }
        }
        let Some((evidence, snippet)) = resolved else {
            drops.push(CapturedDrop {
                reason: DROP_UNRESOLVED,
                label,
            });
            continue;
        };

        // Style/docs are never blocking (pack rubric, daemon-side).
        let proposed = cand.severity;
        let downgraded = proposed == Severity::Blocking
            && matches!(cand.category, Category::Style | Category::Docs);
        let severity = if downgraded {
            Severity::Warning
        } else {
            proposed
        };

        let remediation = cand
            .remediation
            .filter(|r| !r.trim().is_empty())
            .map(|r| truncate_bytes(r.trim(), MAX_FINDING_REMEDIATION_BYTES));

        // Voice gate per finding (M8): drop, never poison publish.
        let voice_texts = [
            cand.title.as_str(),
            cand.body.as_str(),
            remediation.as_deref().unwrap_or(""),
            repro.as_ref().map_or("", |r| r.detail.as_str()),
        ];
        let voice_ok = voice_texts.iter().all(|t| {
            t.is_empty() || check_voice_or_error(t, voice_cfg, VoiceChannel::Comment).is_ok()
        });
        if !voice_ok {
            drops.push(CapturedDrop {
                reason: DROP_VOICE,
                label,
            });
            continue;
        }

        let title = truncate_bytes(cand.title.trim(), MAX_FINDING_TITLE_BYTES);
        let body = truncate_bytes(cand.body.trim(), MAX_FINDING_BODY_BYTES);
        let head: String = snippet.chars().take(80).collect();
        let id = finding_fingerprint(
            cand.category,
            Some(&evidence.path),
            Some(evidence.line_start),
            cand.symbol.as_deref(),
            &head,
        );
        captures.push(CandidateCapture {
            finding: FindingV2 {
                id,
                severity,
                category: cand.category,
                confidence: cand.confidence,
                title,
                body,
                path: Some(evidence.path.clone()),
                line: Some(evidence.line_start),
                line_end: Some(evidence.line_end),
                symbol: cand.symbol.clone(),
                evidence: vec![evidence],
                repro,
                remediation,
                source_finder: "core".to_string(),
                verifier: None,
                legacy: false,
            },
            proposed_severity: proposed,
            finder_confidence: cand.confidence,
            evidence_resolved: true,
            downgraded,
        });
    }

    // Deterministic pre-dedupe cap: severity, then confidence.
    captures.sort_by(|a, b| {
        severity_rank(a.finding.severity)
            .cmp(&severity_rank(b.finding.severity))
            .then(b.finding.confidence.cmp(&a.finding.confidence))
            .then(a.finding.title.cmp(&b.finding.title))
    });
    if captures.len() > MAX_FINDINGS_PER_RUN {
        for extra in captures.drain(MAX_FINDINGS_PER_RUN..) {
            drops.push(CapturedDrop {
                reason: DROP_OVER_CAP,
                label: truncate_bytes(&extra.finding.title, 80),
            });
        }
    }
    (captures, drops)
}

/// One no-tools finder pass with a single repair retry (M4).
/// A second decode failure is an execution failure for the
/// caller to route; transport errors propagate untouched.
pub async fn run_finder_single<C: ChatClient>(
    client: &C,
    model: &str,
    prep: &PrepBundle,
    tools: &RepoTools,
    inputs: &FinderInputs<'_>,
) -> CaduceusResult<FinderOutcome> {
    let mut messages = build_messages(prep, inputs.secret.as_deref());
    let mut last_error = String::new();
    let mut usage_responses: Vec<Option<crate::review::TokenUsage>> = Vec::new();
    let mut model_used = model.to_string();

    for attempt in 0..2 {
        let mut request = finder_request(model, messages.clone());
        request.cancel = inputs.cancel.clone();
        let response: ChatResponse = client.complete(request).await?;
        if !response.model.is_empty() {
            model_used = response.model.clone();
        }
        usage_responses.push(response.usage.clone());

        let content = response.content.clone().unwrap_or_default();
        match parse_candidates(&content) {
            Ok(candidates) => {
                let kept_empty = candidates.is_empty();
                let (captures, drops) =
                    resolve_candidates(candidates, tools, inputs.voice_cfg).await;
                if kept_empty || !captures.is_empty() || attempt == 1 {
                    return Ok(FinderOutcome {
                        captures,
                        drops,
                        usage_responses,
                        model_used,
                        tool_calls: 0,
                        degraded: None,
                    });
                }
                // Candidates existed but all dropped: one repair
                // retry naming the drop reasons (M4).
                let reasons = drops
                    .iter()
                    .map(|d| format!("{}: {}", d.reason, d.label))
                    .collect::<Vec<_>>()
                    .join("; ");
                last_error = format!("all candidates dropped ({reasons})");
            }
            Err(e) => {
                last_error = e;
                if attempt == 1 {
                    break;
                }
            }
        }
        // Repair retry: bounded validation feedback appended.
        let note = truncate_bytes(&last_error, MAX_REPAIR_NOTE_BYTES);
        messages.push(ChatMessage::user(format!(
            "Your previous reply could not be used: {note}\n\
             Reply again with exactly one JSON object matching the schema; \
             cite evidence pointers only inside the diff."
        )));
    }
    Err(CaduceusError::Other(format!(
        "finder decode failed after repair retry: {last_error}"
    )))
}
