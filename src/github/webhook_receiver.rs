//! Log-only webhook receiver core (spike, uncompiled draft).
//!
//! Phase-1 spike for the webhook fast path (design:
//! `internal/webhook-replacement-design-2026-12-20.md` in the
//! project agent store). Scope is deliberately narrow: verify
//! `X-Hub-Signature-256` (dual-secret aware), cap body size,
//! dedup by `X-GitHub-Delivery`, and classify the payload into a
//! log-only hint. **No admission action**: hints are logged, never
//! enqueued. Wiring (module declaration, HTTP binding, persistent
//! dedup store) lands with the compile slot after PR #805.
//!
//! Pinned GitHub semantics (docs.github.com, fetched 2026-12-20):
//! the server must respond within 10s or the delivery is recorded
//! failed; GitHub does **not** automatically redeliver failed
//! deliveries — redelivery is manual (UI/API, recent deliveries
//! listed for 3 days), so the hourly poll reconciler is the
//! backstop for every missed delivery. Manual redelivery is
//! GUID-addressed; dedup here is therefore layered under the
//! downstream (repo, PR, head SHA) admission idempotency, which
//! makes GUID reuse-or-remint both safe.
//!
//! Ingress is profile-selected at deploy time (direct
//! port-forward / tunnel / funnel); this core is transport-free
//! and identical across profiles.

use std::collections::{HashSet, VecDeque};

use sha2::{Digest, Sha256};

/// Spike delivery-log retention bound (in-memory only; the
/// persistent SQLite dedup table is compile-slot work).
const DEDUP_CAP: usize = 10_000;

/// Receiver configuration: dual-secret accept list (current +
/// previous during rotation windows), body cap, and the expected
/// App installation for this daemon.
#[derive(Clone, Debug)]
pub struct ReceiverConfig {
    pub secrets: Vec<String>,
    pub max_body_bytes: usize,
    pub expected_installation_id: Option<i64>,
    /// App slug for self-event detection (events authored by the
    /// bot itself must never become admission hints).
    pub app_slug: String,
}

/// Outcome of one presented delivery. Log-only: every variant is
/// a log line, never a queue mutation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DeliveryOutcome {
    /// Signature valid, first sight of this delivery GUID.
    Accepted(Box<Hint>),
    /// Signature valid but the GUID was already seen (replay or
    /// manual redelivery): ack without reprocessing.
    Duplicate,
    RejectedBadSignature,
    RejectedMalformed,
    RejectedOversized,
    RejectedMissingHeaders,
    RejectedWrongInstallation,
}

/// Log-only classification of a verified payload. Carries the
/// routing fields a later hint worker would fetch-and-classify
/// from; the spike itself acts on none of them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hint {
    pub event_type: String,
    pub action: Option<String>,
    pub repo: Option<String>,
    pub pr_number: Option<u64>,
    pub head_sha: Option<String>,
    pub kind: HintKind,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HintKind {
    PullRequest,
    IssueComment,
    Issues,
    InstallationRepositories,
    SelfEvent,
    Other,
}

/// In-memory GUID dedup with FIFO eviction at `DEDUP_CAP`.
#[derive(Debug, Default)]
pub struct DeliveryDedup {
    seen: HashSet<String>,
    order: VecDeque<String>,
}

impl DeliveryDedup {
    pub fn new() -> Self {
        Self::default()
    }

    /// Record a GUID; returns true when it was already present.
    pub fn record(&mut self, guid: &str) -> bool {
        if !self.seen.insert(guid.to_string()) {
            return true;
        }
        self.order.push_back(guid.to_string());
        while self.order.len() > DEDUP_CAP {
            if let Some(oldest) = self.order.pop_front() {
                self.seen.remove(&oldest);
            }
        }
        false
    }
}

/// HMAC-SHA256 (RFC 2104) over `sha2` — the workspace has no
/// `hmac` crate and the spike adds no dependencies; swap for the
/// crate at the compile slot if preferred.
fn hmac_sha256(key: &[u8], message: &[u8]) -> [u8; 32] {
    const BLOCK: usize = 64; // SHA-256 block size.
    let mut key_block = [0u8; BLOCK];
    if key.len() > BLOCK {
        key_block[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        key_block[..key.len()].copy_from_slice(key);
    }
    let mut inner = Sha256::new();
    inner.update(key_block.iter().map(|b| b ^ 0x36).collect::<Vec<u8>>());
    inner.update(message);
    let inner_hash = inner.finalize();
    let mut outer = Sha256::new();
    outer.update(key_block.iter().map(|b| b ^ 0x5c).collect::<Vec<u8>>());
    outer.update(inner_hash);
    outer.finalize().into()
}

fn decode_hex(text: &str) -> Option<Vec<u8>> {
    if text.len() % 2 != 0 {
        return None;
    }
    let mut out = Vec::with_capacity(text.len() / 2);
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let hi = char::from(bytes[i]).to_digit(16)?;
        let lo = char::from(bytes[i + 1]).to_digit(16)?;
        out.push(((hi << 4) | lo) as u8);
        i += 2;
    }
    Some(out)
}

/// Constant-time-ish equality over equal-length inputs; a length
/// mismatch is an immediate (non-secret) reject.
fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Verify `X-Hub-Signature-256` (`sha256=<hex>`) against any
/// configured secret (dual-accept for rotation windows).
pub fn verify_signature(secrets: &[String], payload: &[u8], header: &str) -> bool {
    let Some(provided_hex) = header.strip_prefix("sha256=") else {
        return false;
    };
    let Some(provided) = decode_hex(provided_hex) else {
        return false;
    };
    // Compute every comparison (no short-circuit): an early
    // exit would leak which secret matched — rotation state —
    // through timing. Empty list ⇒ false (fail closed).
    let mut matched = false;
    for secret in secrets {
        matched |= ct_eq(&hmac_sha256(secret.as_bytes(), payload), &provided);
    }
    matched
}

fn header_value<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_str())
}

/// Classify a verified payload into a log-only hint. Field
/// extraction is tolerant: missing fields yield `None`s, never
/// errors — a malformed hint degrades to "logged, reconciler
/// will catch it".
pub fn classify_hint(event_type: &str, payload: &serde_json::Value, app_slug: &str) -> Hint {
    let action = payload
        .pointer("/action")
        .and_then(|v| v.as_str())
        .map(str::to_string);
    let repo = payload
        .pointer("/repository/full_name")
        .and_then(|v| v.as_str())
        .map(str::to_string);
    let pr_number = payload
        .pointer("/pull_request/number")
        .and_then(|v| v.as_u64())
        .or_else(|| payload.pointer("/issue/number").and_then(|v| v.as_u64()));
    let head_sha = payload
        .pointer("/pull_request/head/sha")
        .and_then(|v| v.as_str())
        .map(str::to_string);
    let sender_login = payload
        .pointer("/sender/login")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let sender_type = payload
        .pointer("/sender/type")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    // GitHub attributes App-authored events to the login
    // "<slug>[bot]"; the bare slug is accepted too — this is an
    // exclusion guard, so over-matching only loses a hint the
    // hourly reconciler backstops, while missing a self-event
    // would admit the bot's own output downstream.
    let bot_login = format!("{app_slug}[bot]");
    let kind = if sender_type == "Bot" && (sender_login == app_slug || sender_login == bot_login) {
        HintKind::SelfEvent
    } else {
        match event_type {
            "pull_request" => HintKind::PullRequest,
            "issue_comment" => HintKind::IssueComment,
            "issues" => HintKind::Issues,
            "installation_repositories" => HintKind::InstallationRepositories,
            _ => HintKind::Other,
        }
    };
    Hint {
        event_type: event_type.to_string(),
        action,
        repo,
        pr_number,
        head_sha,
        kind,
    }
}

/// Process one presented delivery: header presence → size cap →
/// signature → installation pin → dedup → classify + log.
/// Pure decision core; the HTTP binding (compile-slot work)
/// adapts transport headers into `headers` and maps outcomes to
/// status codes (200 ack for Accepted/Duplicate, 400/401 for
/// rejects, 413 oversized — deliberately no retry bait).
pub fn handle_delivery(
    cfg: &ReceiverConfig,
    dedup: &mut DeliveryDedup,
    headers: &[(String, String)],
    body: &[u8],
) -> DeliveryOutcome {
    let (Some(signature), Some(delivery_guid), Some(event_type)) = (
        header_value(headers, "x-hub-signature-256"),
        header_value(headers, "x-github-delivery"),
        header_value(headers, "x-github-event"),
    ) else {
        return DeliveryOutcome::RejectedMissingHeaders;
    };
    if body.len() > cfg.max_body_bytes {
        return DeliveryOutcome::RejectedOversized;
    }
    if !verify_signature(&cfg.secrets, body, signature) {
        return DeliveryOutcome::RejectedBadSignature;
    }
    let payload: serde_json::Value = match serde_json::from_slice(body) {
        Ok(value) => value,
        Err(_) => return DeliveryOutcome::RejectedMalformed,
    };
    if let Some(expected) = cfg.expected_installation_id {
        let actual = payload.pointer("/installation/id").and_then(|v| v.as_i64());
        if actual != Some(expected) {
            return DeliveryOutcome::RejectedWrongInstallation;
        }
    }
    if dedup.record(delivery_guid) {
        return DeliveryOutcome::Duplicate;
    }
    let hint = classify_hint(event_type, &payload, &cfg.app_slug);
    tracing::info!(
        event_type = %hint.event_type,
        action = ?hint.action,
        repo = ?hint.repo,
        pr_number = ?hint.pr_number,
        head_sha = ?hint.head_sha,
        kind = ?hint.kind,
        delivery = %delivery_guid,
        "webhook delivery accepted (log-only spike; no admission action)"
    );
    DeliveryOutcome::Accepted(Box::new(hint))
}
