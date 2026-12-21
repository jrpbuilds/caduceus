//! Buffered chat-completions client (Phase 1 §1.2) over the
//! Phase 0 `LlmConfig` seam.
//!
//! Policy (spec §1.2 + preflight spike S1 defaults):
//! - POST `{base_url}/chat/completions`, redirects never followed,
//!   `Authorization: Bearer` only when a key is configured (the
//!   request URL is built from the configured origin, so the key
//!   cannot leak cross-origin through this client).
//! - Response bodies capped at 2 MiB while streaming.
//! - Retry ×5 with jittered exponential backoff only on
//!   429/500/502/503/504 and transport failures (send-stage and
//!   mid-body drops); `Retry-After` is a floor on the wait, every
//!   delay capped at 60 s; never on 400/401/404. 401 is a
//!   terminal operator fault (classified in `failure_class`).
//! - Structured-output downgrade ladder cached per model:
//!   strict json_schema → json_schema → json_object → text. A
//!   downgrade triggers only on a schema-shaped 400; the ladder
//!   weakens the *request*, never the daemon's typed decode gate.
//! - Error text scrubbed by name and by the resolved key value.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::Duration;

use futures_util::StreamExt;
use reqwest::redirect::Policy;
use serde::Deserialize;
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::github::client::http_helpers::CONNECT_TIMEOUT_SECONDS;
use crate::infra::config::LlmConfig;
use crate::infra::error::{scrub, CaduceusError, CaduceusResult};
use crate::review::TokenUsage;

use super::types::{ChatRequest, ChatResponse, ResponseFormat, ToolCall};

/// Whether a plain-HTTP base URL is acceptable (B10 policy):
/// loopback, private/link-local addresses, single-label hostnames
/// (container DNS), and `.local`/`.lan`/`.internal`/`.home`
/// suffixes. Public HTTP hosts are rejected so a key and diffs
/// never travel in cleartext to the internet.
fn http_host_allowed(url: &Url) -> bool {
    let Some(host) = url.host() else {
        return false;
    };
    match host {
        url::Host::Ipv4(ip) => ip.is_loopback() || ip.is_private() || ip.is_link_local(),
        url::Host::Ipv6(ip) => {
            ip.is_loopback()
                || ip.segments()[0] & 0xffc0 == 0xfe80
                || ip.segments()[0] & 0xfe00 == 0xfc00
        }
        url::Host::Domain(domain) => {
            let domain = domain.to_lowercase();
            domain == "localhost"
                || !domain.contains('.')
                || domain.ends_with(".local")
                || domain.ends_with(".lan")
                || domain.ends_with(".internal")
                || domain.ends_with(".home")
        }
    }
}

/// Host class of a plain-HTTP base URL for operator advisories:
/// the loopback informational case, the allowed private/LAN
/// warning case, and public hosts the engine will refuse.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HttpHostClass {
    Loopback,
    PrivateOrLan,
    Public,
}

/// Classify `url`'s host per [`HttpHostClass`], mirroring the B10
/// [`http_host_allowed`] partition (loopback first, then the
/// allowed private/LAN set, then public).
pub fn classify_http_host(url: &Url) -> HttpHostClass {
    let Some(host) = url.host() else {
        return HttpHostClass::Public;
    };
    match host {
        url::Host::Ipv4(ip) => {
            if ip.is_loopback() {
                HttpHostClass::Loopback
            } else if ip.is_private() || ip.is_link_local() {
                HttpHostClass::PrivateOrLan
            } else {
                HttpHostClass::Public
            }
        }
        url::Host::Ipv6(ip) => {
            if ip.is_loopback() {
                HttpHostClass::Loopback
            } else if ip.segments()[0] & 0xffc0 == 0xfe80 || ip.segments()[0] & 0xfe00 == 0xfc00 {
                HttpHostClass::PrivateOrLan
            } else {
                HttpHostClass::Public
            }
        }
        url::Host::Domain(domain) => {
            let domain = domain.to_lowercase();
            if domain == "localhost" {
                HttpHostClass::Loopback
            } else if !domain.contains('.')
                || domain.ends_with(".local")
                || domain.ends_with(".lan")
                || domain.ends_with(".internal")
                || domain.ends_with(".home")
            {
                HttpHostClass::PrivateOrLan
            } else {
                HttpHostClass::Public
            }
        }
    }
}

/// Endpoint-class route echo for captures (H0-ECHO, design
/// §2.6): a closed classifier over the configured gateway base
/// URL returning `"local"` (loopback / localhost / single-label /
/// `.local|.lan|.internal|.home` hosts — the host classes
/// [`http_host_allowed`] already admits), `"private"` (private or
/// link-local IP literals), `"public"` (anything else admitted),
/// or `""` (unstamped: no base URL, empty, or unparseable). The
/// raw scheme/host/path never survives — gateway URLs can identify
/// deployments, so only the class is persisted.
pub fn route_class(base_url: Option<&str>) -> String {
    let Some(raw) = base_url.map(str::trim).filter(|raw| !raw.is_empty()) else {
        return String::new();
    };
    let Ok(url) = Url::parse(raw) else {
        return String::new();
    };
    let Some(host) = url.host() else {
        return String::new();
    };
    let class = match host {
        url::Host::Ipv4(ip) => {
            if ip.is_loopback() {
                "local"
            } else if ip.is_private() || ip.is_link_local() {
                "private"
            } else {
                "public"
            }
        }
        url::Host::Ipv6(ip) => {
            if ip.is_loopback() {
                "local"
            } else if ip.segments()[0] & 0xffc0 == 0xfe80 || ip.segments()[0] & 0xfe00 == 0xfc00 {
                "private"
            } else {
                "public"
            }
        }
        url::Host::Domain(domain) => {
            let domain = domain.to_lowercase();
            if domain == "localhost"
                || !domain.contains('.')
                || domain.ends_with(".local")
                || domain.ends_with(".lan")
                || domain.ends_with(".internal")
                || domain.ends_with(".home")
            {
                "local"
            } else {
                "public"
            }
        }
    };
    class.to_string()
}
/// Buffered response cap (spec §1.2 budgets).
/// Per-request HTTP timeout (step-specs D5): a code constant,
/// not YAML. The engine run deadline is a separate bound
/// (`cfg.worker_timeout_seconds` at the dispatch seam).
pub const LLM_REQUEST_TIMEOUT: Duration = Duration::from_secs(300);

pub const MAX_RESPONSE_BYTES: usize = 2 * 1024 * 1024;
/// Retries after the first attempt for retryable statuses and
/// transport failures: five retries (six sends) with sleeps
/// between attempts before the failure surfaces — the
/// run-survival contract the daemon's Infrastructure requeue
/// builds on (provider-retry audit, 2026-12-18).
pub const DEFAULT_MAX_RETRIES: usize = 5;
/// First backoff delay; doubles per retry under equal jitter
/// (actual wait in `[nominal/2, nominal]`), `Retry-After` acting
/// as a floor, every delay capped at [`MAX_RETRY_DELAY`].
pub const DEFAULT_BASE_DELAY: Duration = Duration::from_secs(1);
const MAX_RETRY_DELAY: Duration = Duration::from_secs(60);
/// Cumulative ceiling on backoff sleep across one `complete()`
/// call. The per-delay cap alone would let five server-directed
/// 60s `Retry-After` floors sum to 300s of sleeps on top of
/// attempt time; once the next delay would exceed this budget
/// the retry loop stops and surfaces exhaustion exactly like a
/// spent retry count. Attempt durations remain bounded by the
/// per-request timeout, and the engine deadline bounds the run.
const MAX_RETRY_SLEEP_BUDGET: Duration = Duration::from_secs(120);
const RETRYABLE_STATUSES: [u16; 5] = [429, 500, 502, 503, 504];

/// Replace every occurrence of the resolved secret value (when at
/// least 8 chars, so short/common strings cannot deface unrelated
/// text) with a redaction marker. Applied after name-based
/// `scrub` at every egress point that handled the key.
pub fn redact_secret_value(text: &str, secret: Option<&str>) -> String {
    match secret {
        Some(value) if value.len() >= 8 => text.replace(value, "«redacted»"),
        _ => text.to_string(),
    }
}

fn clean_error_text(text: &str, secret: Option<&str>) -> String {
    redact_secret_value(&scrub(text), secret)
}

/// Buffered chat client. The engine is generic over this trait;
/// tests substitute scripted fakes implementing the same shape.
pub trait ChatClient {
    /// One buffered completion. `cancel` is an explicit
    /// caller-owned token (M6): `Some` makes backoff sleeps and
    /// between-attempt checks cancellable; the trait is
    /// dyn-compatible so the daemon can hold `Arc<dyn ChatClient>`.
    fn complete(
        &self,
        request: ChatRequest,
        cancel: Option<CancellationToken>,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = CaduceusResult<ChatResponse>> + Send + '_>,
    >;
}

/// Always-unavailable client for wiring seams (no base URL
/// configured): every call fails as the terminal not-configured
/// shape (`LlmApi` status 0) so classification routes Terminal.
#[derive(Clone, Debug, Default)]
pub struct UnavailableChatClient;

impl ChatClient for UnavailableChatClient {
    fn complete(
        &self,
        _request: ChatRequest,
        _cancel: Option<CancellationToken>,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = CaduceusResult<ChatResponse>> + Send + '_>,
    > {
        Box::pin(async {
            Err(CaduceusError::LlmApi {
                status: 0,
                message: "llm endpoint is not configured".to_string(),
            })
        })
    }
}

/// Reqwest-backed [`ChatClient`] for OpenAI-compatible gateways.
pub struct ReqwestChatClient {
    base_url: Url,
    api_key: Option<String>,
    http: reqwest::Client,
    max_retries: usize,
    base_delay: Duration,
    retry_sleep_budget: Duration,
    /// Per-model ladder level: 0 strict, 1 non-strict, 2
    /// json_object, 3 text.
    ladder: Mutex<HashMap<String, u8>>,
    /// HTTP sends performed by this client (every
    /// `builder.send()` attempt, including retries and ladder
    /// downgrade resends). The probe budgets attempts from this
    /// counter's delta; it is never derived from usage counts.
    sends: AtomicU64,
    /// SplitMix64 state for backoff jitter. Seeded per client;
    /// `with_jitter_seed` pins it for deterministic tests. The
    /// jitter only spreads retry waits — it carries no entropy
    /// requirement.
    jitter_state: AtomicU64,
}

/// Ladder format-order version, part of the capability-row key
/// (see `capabilities`): bumped whenever the ladder's tier order
/// or meaning changes, invalidating persisted rows wholesale.
/// Provenance only — never confused with `ENGINE_VERSION`, which
/// likewise never keys capability rows.
pub const LADDER_VERSION: u32 = 1;

impl std::fmt::Debug for ReqwestChatClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReqwestChatClient")
            .field("base_url", &self.base_url)
            .field("api_key", &self.api_key.as_ref().map(|_| "<redacted>"))
            .field("max_retries", &self.max_retries)
            .field("base_delay", &self.base_delay)
            .field("retry_sleep_budget", &self.retry_sleep_budget)
            .finish()
    }
}

/// Gateway-base validation shared by [`ReqwestChatClient::new`]
/// and `sandbox.base_url` load validation (OCI model parity
/// slice 1, #710): http/https scheme, http only for loopback,
/// private, or link-local IPs, localhost, single-label hosts,
/// and `.local`/`.lan`/`.internal`/`.home` suffixes; no userinfo, no
/// query/fragment, and the path must not end with the
/// `/chat/completions` endpoint itself (trim-then-suffix, so a
/// trailing slash does not disguise the endpoint). Returns the
/// parsed URL; the reason strings are key-name-free here — the
/// caller prefixes its own field name, and no reason echoes
/// userinfo or query material.
pub(crate) fn validate_gateway_base_url(raw: &str) -> Result<Url, String> {
    let base_url = Url::parse(raw).map_err(|err| format!("invalid base URL: {err}"))?;
    match base_url.scheme() {
        "https" => {}
        "http" if http_host_allowed(&base_url) => {}
        "http" => {
            return Err(
                "http:// is only allowed for loopback, private, or single-label/LAN hosts; \
                 use https:// otherwise"
                    .to_string(),
            );
        }
        _ => {
            // No interpolation: a colon-prefixed credential-shaped
            // input parses its prefix as the scheme, and reasons
            // never echo raw input (gen=6 disposition).
            return Err("scheme must be http or https".to_string());
        }
    }
    if base_url
        .path()
        .trim_end_matches('/')
        .ends_with("/chat/completions")
    {
        return Err(
            "must be the gateway base, not the /chat/completions endpoint itself".to_string(),
        );
    }
    if !base_url.username().is_empty() || base_url.password().is_some() {
        return Err("must not contain userinfo".to_string());
    }
    if base_url.query().is_some() || base_url.fragment().is_some() {
        return Err("must not contain a query or fragment".to_string());
    }
    Ok(base_url)
}

impl ReqwestChatClient {
    /// Build from the Phase 0 seam config. `base_url` is validated
    /// here (the consumer the Phase 0 config deferred to): http or
    /// https, no userinfo, no query/fragment.
    pub fn new(llm: &LlmConfig, request_timeout: Duration) -> CaduceusResult<Self> {
        // B10: no silent public-provider default. An unset
        // base_url is a terminal NotConfigured fault (status 0,
        // classified Terminal) — never implicit egress to a
        // third-party origin with the operator's key and diffs.
        let Some(raw) = llm
            .base_url
            .as_deref()
            .map(str::trim)
            .filter(|raw| !raw.is_empty())
        else {
            return Err(CaduceusError::LlmApi {
                status: 0,
                message: "CADUCEUS_LLM_BASE_URL is not configured; the in-process \
                          engine has no default endpoint"
                    .to_string(),
            });
        };
        let base_url = validate_gateway_base_url(raw).map_err(|reason| CaduceusError::LlmApi {
            status: 0,
            message: format!("CADUCEUS_LLM_BASE_URL {reason}"),
        })?;
        if let Some(api_key) = &llm.api_key {
            crate::infra::error::register_secret_value(api_key);
        }
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(CONNECT_TIMEOUT_SECONDS))
            .timeout(request_timeout)
            .redirect(Policy::none())
            .user_agent(format!("caduceus/{}", env!("CARGO_PKG_VERSION")))
            .build()?;
        Ok(Self {
            base_url,
            api_key: llm.api_key.clone(),
            http,
            max_retries: DEFAULT_MAX_RETRIES,
            base_delay: DEFAULT_BASE_DELAY,
            retry_sleep_budget: MAX_RETRY_SLEEP_BUDGET,
            ladder: Mutex::new(HashMap::new()),
            sends: AtomicU64::new(0),
            jitter_state: AtomicU64::new(
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos() as u64)
                    .unwrap_or(0x9E37_79B9_7F4A_7C15)
                    ^ (std::process::id() as u64).wrapping_mul(0x2545_F491_4F6C_DD1D),
            ),
        })
    }

    /// Test seam: override the retry count (0 = no retries).
    pub fn with_max_retries(mut self, max_retries: usize) -> Self {
        self.max_retries = max_retries;
        self
    }

    /// Test seam: override the first backoff delay.
    pub fn with_base_delay(mut self, base_delay: Duration) -> Self {
        self.base_delay = base_delay;
        self
    }

    /// Test seam: override the cumulative retry-sleep budget.
    pub fn with_retry_sleep_budget(mut self, budget: Duration) -> Self {
        self.retry_sleep_budget = budget;
        self
    }

    /// Test seam: pin the jitter source so backoff sequences are
    /// deterministic under test (bounds assertions on
    /// `retry_delay_for_tests`).
    pub fn with_jitter_seed(self, seed: u64) -> Self {
        self.jitter_state.store(seed, Ordering::SeqCst);
        self
    }

    /// Test seam (mirrors the `*_for_tests` predicates elsewhere):
    /// the backoff delay this client would sleep after retry
    /// index `retry_index` given an optional server `Retry-After`.
    pub fn retry_delay_for_tests(
        &self,
        retry_index: usize,
        retry_after: Option<Duration>,
    ) -> Duration {
        self.backoff(retry_index, retry_after)
    }

    /// HTTP sends performed by this client so far (first
    /// attempts, retries, and downgrade resends alike). The
    /// capability probe budgets in this unit — actual sends,
    /// never usage aggregates (whose unit is completed
    /// `complete()` responses).
    pub fn send_count(&self) -> u64 {
        self.sends.load(Ordering::SeqCst)
    }

    /// Seed the ladder level for `model` (clamped to the text
    /// rung). Used by the capability probe per-tier fresh clients
    /// and, from the persistence follow-on, by tick entry from
    /// the persisted row's effective level.
    pub fn seed_model_level(&self, model: &str, level: u8) {
        if let Ok(mut map) = self.ladder.lock() {
            map.insert(model.to_string(), level.min(3));
        }
    }

    /// Current ladder level for `model` (0 when unseeded). The
    /// probe reads this back after a tier call on a fresh client:
    /// a bump during the call means the gateway rejected that
    /// tier's shape loudly (400), distinct from a silent
    /// FAIL-DROP 200.
    pub fn model_ladder_level(&self, model: &str) -> u8 {
        self.ladder_level(model)
    }

    fn endpoint(&self) -> Url {
        let mut url = self.base_url.clone();
        let path = format!("{}/chat/completions", url.path().trim_end_matches('/'));
        url.set_path(&path);
        url.set_query(None);
        url
    }

    fn ladder_level(&self, model: &str) -> u8 {
        self.ladder
            .lock()
            .ok()
            .and_then(|map| map.get(model).copied())
            .unwrap_or(0)
    }

    fn bump_ladder_to(&self, model: &str, target: u8) {
        if let Ok(mut map) = self.ladder.lock() {
            let entry = map.entry(model.to_string()).or_insert(0);
            *entry = (*entry).max(target.min(3));
        }
    }

    /// Apply the cached ladder level for `model` to a requested
    /// format. Non-schema requests pass through untouched.
    fn effective_format(&self, model: &str, requested: &ResponseFormat) -> ResponseFormat {
        let level = self.ladder_level(model);
        match (requested, level) {
            (ResponseFormat::JsonSchema { name, schema }, 0) => ResponseFormat::JsonSchema {
                name: name.clone(),
                schema: schema.clone(),
            },
            (ResponseFormat::JsonSchemaStrict { name, schema }, 0) => {
                ResponseFormat::JsonSchemaStrict {
                    name: name.clone(),
                    schema: schema.clone(),
                }
            }
            (
                ResponseFormat::JsonSchemaStrict { name, schema }
                | ResponseFormat::JsonSchema { name, schema },
                1,
            ) => ResponseFormat::JsonSchema {
                name: name.clone(),
                schema: schema.clone(),
            },
            (ResponseFormat::JsonSchemaStrict { .. } | ResponseFormat::JsonSchema { .. }, 2) => {
                ResponseFormat::JsonObject
            }
            (ResponseFormat::JsonSchemaStrict { .. } | ResponseFormat::JsonSchema { .. }, _) => {
                ResponseFormat::Text
            }
            (other, _) => other.clone(),
        }
    }

    fn error_message(&self, body: &[u8]) -> String {
        let text = String::from_utf8_lossy(body);
        let excerpt: String = text.chars().take(512).collect();
        clean_error_text(&excerpt, self.api_key.as_deref())
    }

    /// Next SplitMix64 output: the jitter source. Advances the
    /// counter by the golden-gamma increment and mixes, so
    /// consecutive calls are uncorrelated enough to spread waits.
    fn next_jitter(&self) -> u64 {
        let mut z = self
            .jitter_state
            .fetch_add(0x9E37_79B9_7F4A_7C15, Ordering::SeqCst)
            .wrapping_add(0x9E37_79B9_7F4A_7C15);
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// Equal-jitter exponential backoff: the nominal delay
    /// doubles per retry (`base_delay * 2^retry_index`, capped);
    /// the actual wait is uniform in `[nominal/2, nominal]` so
    /// concurrent clients do not retry in lockstep against a
    /// recovering gateway. A server `Retry-After` is a FLOOR on
    /// the wait (itself capped), never an override below the
    /// jittered exponential; the total wait stays capped.
    fn backoff(&self, retry_index: usize, retry_after: Option<Duration>) -> Duration {
        let factor = 1u32.checked_shl(retry_index as u32).unwrap_or(u32::MAX);
        let nominal = (self.base_delay * factor).min(MAX_RETRY_DELAY);
        let half = nominal / 2;
        let half_ms = half.as_millis() as u64;
        let jitter = if half_ms == 0 {
            Duration::ZERO
        } else {
            Duration::from_millis(self.next_jitter() % (half_ms + 1))
        };
        let mut delay = half + jitter;
        if let Some(server_min) = retry_after {
            delay = delay.max(server_min.min(MAX_RETRY_DELAY));
        }
        delay.min(MAX_RETRY_DELAY)
    }

    async fn sleep_or_cancelled(
        delay: Duration,
        cancel: &Option<CancellationToken>,
    ) -> CaduceusResult<()> {
        match cancel {
            Some(token) => {
                tokio::select! {
                    () = tokio::time::sleep(delay) => Ok(()),
                    () = token.cancelled() => Err(CaduceusError::Cancelled),
                }
            }
            None => {
                tokio::time::sleep(delay).await;
                Ok(())
            }
        }
    }

    /// One HTTP attempt. `Ok` = parsed response; `Err(Retryable)`
    /// = transient status/transport worth a backoff retry;
    /// `Err(Downgrade)` = schema-shaped 400, ladder bumped;
    /// `Err(Terminal)` = final error to return.
    async fn send_once(
        &self,
        request: &ChatRequest,
        requested_format: &Option<ResponseFormat>,
        rung_used: u8,
    ) -> Result<ChatResponse, SendOutcome> {
        let body = serde_json::to_vec(request)
            .map_err(|err| SendOutcome::Terminal(CaduceusError::Json(err)))?;
        let mut builder = self
            .http
            .post(self.endpoint())
            .header("content-type", "application/json")
            .body(body);
        if let Some(key) = &self.api_key {
            builder = builder.bearer_auth(key);
        }
        // Count immediately before the send: a request that
        // failed serialisation above never reached the wire and
        // must not count as an attempt.
        self.sends.fetch_add(1, Ordering::SeqCst);
        let response = match builder.send().await {
            Ok(response) => response,
            Err(err) if err.is_timeout() || err.is_connect() => {
                return Err(SendOutcome::Retryable {
                    status: 0,
                    retry_after: None,
                });
            }
            Err(err) => return Err(SendOutcome::Terminal(CaduceusError::Http(err))),
        };
        let status = response.status();
        let retry_after = parse_retry_after(response.headers());
        if status.is_success() {
            let bytes =
                read_bounded(response, MAX_RESPONSE_BYTES)
                    .await
                    .map_err(|err| match err {
                        CaduceusError::Other(_) => SendOutcome::Terminal(CaduceusError::LlmApi {
                            // 413: deterministic oversized body — terminal
                            // (M1), never an infrastructure requeue loop.
                            status: 413,
                            message: "response body exceeded the 2 MiB cap".to_string(),
                        }),
                        // Transport failure surfaced while streaming
                        // the body (mid-response drop): retryable
                        // exactly like a send-stage timeout/connect
                        // failure — never a terminal Http.
                        CaduceusError::Http(_) => SendOutcome::Retryable {
                            status: 0,
                            retry_after: None,
                        },
                        other => SendOutcome::Terminal(other),
                    })?;
            return parse_wire_response(&bytes, self.api_key.as_deref()).map_err(|message| {
                SendOutcome::Terminal(CaduceusError::LlmApi {
                    status: status.as_u16(),
                    message,
                })
            });
        }
        let error_body = read_bounded(response, MAX_RESPONSE_BYTES)
            .await
            .unwrap_or_default();
        let status_code = status.as_u16();
        if status_code == 400 {
            // Refusal-shaped API error (content_filter): deterministic
            // for this prompt — a terminal typed refusal preserving
            // the reason, never a ladder downgrade (which would
            // poison the per-model ladder cache for every later call).
            let refusal_shaped = serde_json::from_slice::<serde_json::Value>(&error_body)
                .ok()
                .and_then(|body| body.get("error").cloned())
                .is_some_and(|error| {
                    ["code", "type"].iter().any(|key| {
                        error
                            .get(*key)
                            .and_then(serde_json::Value::as_str)
                            .is_some_and(|value| {
                                value.eq_ignore_ascii_case("content_filter")
                                    || value.eq_ignore_ascii_case("refusal")
                            })
                    })
                });
            if refusal_shaped {
                return Err(SendOutcome::Terminal(CaduceusError::ModelRefusal {
                    reason: self.error_message(&error_body),
                }));
            }
        }
        if status_code == 400 && self.ladder_level(&request.model) < 3 {
            if let Some(
                ResponseFormat::JsonSchemaStrict { .. } | ResponseFormat::JsonSchema { .. },
            ) = requested_format
            {
                // Keyword-independent fallback (M3): any 400 to a
                // schema-asking request walks the ladder once per
                // rung (cached per model, so bounded); gateways
                // whose 400 body never mentions response_format
                // still get the downgrade. Raise only past the
                // rung this send used: a concurrent send still
                // in flight at a stale rung must not skip past
                // a rung another send just proved works.
                self.bump_ladder_to(&request.model, rung_used + 1);
                return Err(SendOutcome::Downgrade);
            }
        }
        let message = self.error_message(&error_body);
        if RETRYABLE_STATUSES.contains(&status_code) {
            return Err(SendOutcome::Retryable {
                status: status_code,
                retry_after,
            });
        }
        Err(SendOutcome::Terminal(CaduceusError::LlmApi {
            status: status_code,
            message,
        }))
    }
}

enum SendOutcome {
    Retryable {
        /// HTTP status, or 0 for a transport failure.
        status: u16,
        retry_after: Option<Duration>,
    },
    Downgrade,
    Terminal(CaduceusError),
}

fn parse_retry_after(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    let value = headers.get(reqwest::header::RETRY_AFTER)?;
    let text = value.to_str().ok()?.trim();
    let seconds: u64 = text.parse().ok()?;
    Some(Duration::from_secs(seconds))
}

async fn read_bounded(response: reqwest::Response, cap: usize) -> CaduceusResult<Vec<u8>> {
    let mut buf: Vec<u8> = Vec::new();
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk?;
        if buf.len() + chunk.len() > cap {
            return Err(CaduceusError::Other(
                "llm response body too large".to_string(),
            ));
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

#[derive(Debug, Deserialize)]
struct WireResponse {
    #[serde(default)]
    model: String,
    choices: Vec<WireChoice>,
    #[serde(default)]
    usage: Option<serde_json::Value>,
}

#[derive(Debug, Deserialize)]
struct WireChoice {
    message: WireMessage,
    #[serde(default)]
    finish_reason: Option<String>,
}

#[derive(Debug, Deserialize)]
struct WireMessage {
    #[serde(default)]
    content: Option<String>,
    #[serde(default)]
    tool_calls: Option<Vec<ToolCall>>,
    #[serde(flatten)]
    extra: serde_json::Map<String, serde_json::Value>,
}

/// Tolerant usage extraction (usage is advisory only): some
/// gateways emit string-typed or otherwise garbage usage
/// alongside valid content. Only JSON-number fields count; a
/// usage value with no numeric field yields `None` (reported as
/// absent downstream), never a parse failure of the whole
/// response.
///
/// Canonical legs (CAD-119) derive under the OpenAI-wire subset
/// convention shared by every Tier 1 endpoint (prompt inclusive
/// of cache subsets; reasoning inside completion): Experiential
/// Chat, OpenRouter Chat, and LiteLLM's single normalised shape
/// all present it. `provider_total` is the reconciliation
/// witness: the disjoint reasoning derivation is chosen only
/// when the subset reading fails to reconcile and the disjoint
/// reading matches. Unresolved mismatches keep the subset legs
/// with `legs_complete = false`; token counting stays
/// total-preferred regardless. Completeness is conditional
/// (#738): `legs_complete` also holds when the reported legs
/// alone sum to the reported total — the identity pins each
/// unreported leg at zero, so gateways that never report
/// cache-write or reasoning no longer read incomplete by
/// default. This mirrors the disclosure identity in
/// `billed_equivalent_tokens` exactly. Cost witnesses convert once to
/// integer micro-USD here: `cost` is charged telemetry (discounts
/// and fees never judge); `cost_details.upstream_*` is the
/// undiscounted upstream basis where a gateway exposes it.
fn extract_usage(value: &serde_json::Value) -> Option<TokenUsage> {
    let object = value.as_object()?;
    let numeric = |field: &str| object.get(field).and_then(serde_json::Value::as_u64);
    let prompt_tokens = numeric("prompt_tokens");
    let completion_tokens = numeric("completion_tokens");
    let total_tokens = numeric("total_tokens");
    let detail = |parent: &str, field: &str| -> Option<u64> {
        object
            .get(parent)
            .and_then(serde_json::Value::as_object)
            .and_then(|map| map.get(field))
            .and_then(serde_json::Value::as_u64)
    };
    let cache_read = detail("prompt_tokens_details", "cached_tokens");
    let cache_write = detail("prompt_tokens_details", "cache_write_tokens");
    let reasoning_reported = detail("completion_tokens_details", "reasoning_tokens");
    let dollars_to_micro = |dollars: f64| -> Option<u64> {
        // Bounded conversion: a finite-but-astronomical provider
        // value must read as absent, never saturate to u64::MAX
        // (rung-1 judging would fire any ceiling on garbage).
        let scaled = dollars * 1_000_000.0;
        if dollars.is_finite() && dollars >= 0.0 && scaled.is_finite() && scaled < u64::MAX as f64 {
            Some(scaled.round() as u64)
        } else {
            None
        }
    };
    let reported_charged_micro_usd = object
        .get("cost")
        .and_then(serde_json::Value::as_f64)
        .and_then(dollars_to_micro);
    let cost_detail = |field: &str| -> Option<f64> {
        object
            .get("cost_details")
            .and_then(serde_json::Value::as_object)
            .and_then(|map| map.get(field))
            .and_then(serde_json::Value::as_f64)
    };
    let upstream_micro_usd = match cost_detail("upstream_inference_cost") {
        Some(combined) => dollars_to_micro(combined),
        None => {
            let prompt_cost = cost_detail("upstream_inference_prompt_cost");
            let completion_cost = cost_detail("upstream_inference_completions_cost");
            match (prompt_cost, completion_cost) {
                (None, None) => None,
                _ => dollars_to_micro(prompt_cost.unwrap_or(0.0) + completion_cost.unwrap_or(0.0)),
            }
        }
    };
    let is_byok = object.get("is_byok").and_then(serde_json::Value::as_bool);
    if prompt_tokens.is_none()
        && completion_tokens.is_none()
        && total_tokens.is_none()
        && cache_read.is_none()
        && cache_write.is_none()
        && reasoning_reported.is_none()
        && reported_charged_micro_usd.is_none()
        && upstream_micro_usd.is_none()
        && is_byok.is_none()
    {
        return None;
    }
    let input_uncached = match (prompt_tokens, cache_read, cache_write) {
        (Some(prompt), Some(read), write) => Some(
            prompt
                .saturating_sub(read)
                .saturating_sub(write.unwrap_or(0)),
        ),
        (Some(prompt), None, Some(write)) => Some(prompt.saturating_sub(write)),
        _ => None,
    };
    let input_side = match input_uncached {
        Some(value) => value
            .saturating_add(cache_read.unwrap_or(0))
            .saturating_add(cache_write.unwrap_or(0)),
        None => prompt_tokens.unwrap_or(0),
    };
    let (output_visible, reasoning, output_reconciled) =
        match (completion_tokens, reasoning_reported) {
            (Some(completion), Some(reasoning)) => {
                let subset_ok =
                    total_tokens.is_none_or(|total| input_side.saturating_add(completion) == total);
                let disjoint_ok = total_tokens.is_some_and(|total| {
                    input_side
                        .saturating_add(completion)
                        .saturating_add(reasoning)
                        == total
                });
                if subset_ok {
                    (
                        Some(completion.saturating_sub(reasoning)),
                        Some(reasoning),
                        true,
                    )
                } else if disjoint_ok {
                    (Some(completion), Some(reasoning), true)
                } else {
                    (
                        Some(completion.saturating_sub(reasoning)),
                        Some(reasoning),
                        false,
                    )
                }
            }
            (Some(completion), None) => {
                let reconciled =
                    total_tokens.is_none_or(|total| input_side.saturating_add(completion) == total);
                (Some(completion), None, reconciled)
            }
            (None, Some(reasoning)) => (None, Some(reasoning), false),
            (None, None) => (None, None, total_tokens.is_none()),
        };
    let mut usage = TokenUsage {
        prompt_tokens,
        completion_tokens,
        total_tokens,
        input_uncached,
        cache_read,
        cache_write,
        output_visible,
        reasoning,
        reported_charged_micro_usd,
        upstream_micro_usd,
        is_byok,
        legs_complete: false,
        tool_calls: 0,
        legs_incomplete_reasons: Vec::new(),
        prompt_prime_bytes: None,
        prompt_history_bytes: None,
        prompt_schema_bytes: None,
        diet_rewrote_before_send: false,
        http_attempts: 0,
        retry_sleep_ms: 0,
    };
    // Conditional completeness (#738/#753): see the
    // `legs_complete` field doc and `TokenUsage::reported_legs_sum`.
    usage.legs_complete = usage
        .total_tokens
        .is_some_and(|total| usage.reported_legs_sum() == total)
        || (usage.all_legs_reported() && output_reconciled && usage.total_tokens.is_none());
    // T5d (#737): stamp the absent-leg codes at this seam — the
    // only place the provider-reported shapes are in hand.
    // Unconditional: under conditional completeness a
    // reconciled row names its absent legs here while
    // `legs_complete` reads true, so non-empty reasons do not
    // imply incompleteness (the coarse flag-mirror cause is
    // `legs_incomplete_reason`). Visibility only.
    usage.legs_incomplete_reasons = usage.derive_legs_incomplete_reasons();
    Some(usage)
}

fn parse_wire_response(bytes: &[u8], secret: Option<&str>) -> Result<ChatResponse, String> {
    let wire: WireResponse = serde_json::from_slice(bytes)
        .map_err(|err| clean_error_text(&format!("unparseable response: {err}"), secret))?;
    let choice = wire
        .choices
        .into_iter()
        .next()
        .ok_or_else(|| "response had no choices".to_string())?;
    // Accumulate tool calls by id (S1 default): first-seen order
    // wins; a repeated id concatenates its argument chunks.
    let mut tool_calls: Vec<ToolCall> = Vec::new();
    for call in choice.message.tool_calls.unwrap_or_default() {
        match tool_calls
            .iter_mut()
            .find(|existing| existing.id == call.id)
        {
            Some(existing) => existing.arguments.push_str(&call.arguments),
            None => tool_calls.push(call),
        }
    }
    // T5a (#737): the per-response tool-call count rides the
    // usage row (distinct ids after accumulation above).
    let usage = wire
        .usage
        .as_ref()
        .and_then(extract_usage)
        .map(|mut usage| {
            usage.tool_calls = u32::try_from(tool_calls.len()).unwrap_or(u32::MAX);
            usage
        });
    Ok(ChatResponse {
        content: choice.message.content,
        tool_calls,
        usage,
        model: wire.model,
        finish_reason: choice.finish_reason,
        raw_message: if choice.message.extra.is_empty() {
            None
        } else {
            Some(serde_json::Value::Object(choice.message.extra))
        },
        http_attempts: 0,
        retry_sleep_ms: 0,
    })
}

impl ChatClient for ReqwestChatClient {
    fn complete(
        &self,
        request: ChatRequest,
        cancel: Option<CancellationToken>,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = CaduceusResult<ChatResponse>> + Send + '_>,
    > {
        Box::pin(self.complete_inner(request, cancel))
    }
}

impl ReqwestChatClient {
    async fn complete_inner(
        &self,
        mut request: ChatRequest,
        cancel: Option<CancellationToken>,
    ) -> CaduceusResult<ChatResponse> {
        // The ladder always maps the *caller's* requested format;
        // the effective format is recomputed per attempt so a
        // downgrade mid-loop is picked up immediately.
        let requested_format = request.response_format.clone();
        let mut retries_left = self.max_retries;
        let mut retry_index = 0usize;
        let mut slept = Duration::ZERO;
        // H0-ECHO transport echo: HTTP sends attributable to this
        // one `complete()` call (retries + ladder downgrade
        // resends), counted per loop iteration before `send_once`
        // so the figure is exact and race-free (the client-wide
        // `sends` atomic stays probe-only).
        let mut attempts: u32 = 0;
        loop {
            if let Some(token) = &cancel {
                if token.is_cancelled() {
                    return Err(CaduceusError::Cancelled);
                }
            }
            let mut rung_used = 0;
            if let Some(format) = &requested_format {
                let effective = self.effective_format(&request.model, format);
                // The rung actually sent, read off the effective
                // format: a non-strict request at ladder 0 already
                // occupies rung 1, so its 400 must raise past
                // rung 1 in one step, not resend identically.
                rung_used = match &effective {
                    ResponseFormat::JsonSchema { .. } => 1,
                    ResponseFormat::JsonObject => 2,
                    ResponseFormat::Text => 3,
                    _ => 0,
                };
                request.response_format = Some(effective);
            }
            attempts = attempts.saturating_add(1);
            match self.send_once(&request, &requested_format, rung_used).await {
                Ok(mut response) => {
                    // Single stamp home for the H0-ECHO transport
                    // echo (design §2.4): attempts incl. retries and
                    // downgrade resends; `slept` is the existing
                    // backoff accumulator, no new accounting.
                    response.http_attempts = attempts;
                    response.retry_sleep_ms = u64::try_from(slept.as_millis()).unwrap_or(u64::MAX);
                    return Ok(response);
                }
                Err(SendOutcome::Downgrade) => continue,
                Err(SendOutcome::Retryable {
                    status,
                    retry_after,
                }) => {
                    let delay = self.backoff(retry_index, retry_after);
                    // Exhausted when the retry count is spent OR
                    // the next sleep would exceed the cumulative
                    // sleep budget (per-delay caps alone would let
                    // server-directed 60s floors sum unboundedly).
                    // Status 0 here means transport exhaustion
                    // (timeout/connect), which is infrastructure,
                    // not the terminal not-configured shape the
                    // same sentinel means at construction (M1):
                    // surface it as 503 so classification keeps
                    // gateway outages retryable.
                    if retries_left == 0 || slept + delay > self.retry_sleep_budget {
                        let status = if status == 0 { 503 } else { status };
                        return Err(CaduceusError::LlmApi {
                            status,
                            message: "retry budget exhausted on retryable LLM status".to_string(),
                        });
                    }
                    retries_left -= 1;
                    retry_index += 1;
                    slept += delay;
                    Self::sleep_or_cancelled(delay, &cancel).await?;
                }
                Err(SendOutcome::Terminal(err)) => return Err(err),
            }
        }
    }
}
