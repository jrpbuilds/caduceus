//! Buffered chat-completions client over the `LlmConfig` seam.
//! POST `{base_url}/chat/completions`, redirects never followed,
//! `Authorization: Bearer` only when a key is configured.
//! Bodies are capped at 2 MiB; retries use jittered exponential
//! backoff on retryable statuses, with `Retry-After` as a floor
//! capped at `MAX_RETRY_DELAY`.
//! Error text is scrubbed by name and by the resolved key value.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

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

/// Whether a plain-HTTP base URL is acceptable: loopback,
/// private/link-local, single-label, and `.local`/`.lan`/
/// `.internal`/`.home` hosts. Public HTTP hosts are rejected.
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

/// Host class for operator advisories: loopback, allowed
/// private/LAN, and public hosts the engine will refuse.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HttpHostClass {
    Loopback,
    PrivateOrLan,
    Public,
}

/// Classify per [`HttpHostClass`], mirroring [`http_host_allowed`]
/// (loopback first, then the allowed private/LAN set, then public).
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

/// Endpoint-class route echo for captures: `"local"`, `"private"`,
/// or `"public"`; `""` when unstamped. Never the raw URL/host —
/// gateway URLs can identify deployments, so only the class persists.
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
/// Per-request HTTP timeout: a code constant, not YAML. The
/// engine run deadline is a separate bound at the dispatch seam.
pub const LLM_REQUEST_TIMEOUT: Duration = Duration::from_secs(300);

pub const MAX_RESPONSE_BYTES: usize = 2 * 1024 * 1024;
/// Retries after the first attempt (five retries, six sends)
/// for retryable statuses and transport failures, before the
/// failure surfaces to the daemon's requeue classification.
pub const DEFAULT_MAX_RETRIES: usize = 5;
/// First backoff delay; doubles per retry under equal jitter,
/// `Retry-After` as floor, every delay capped at [`MAX_RETRY_DELAY`].
pub const DEFAULT_BASE_DELAY: Duration = Duration::from_secs(1);
const MAX_RETRY_DELAY: Duration = Duration::from_secs(60);
/// Cumulative ceiling on backoff sleep across one `complete()`
/// call: per-delay caps alone would let server-directed floors
/// sum far beyond this; exceeding it surfaces exhaustion like a
/// spent retry count. Attempt time stays bounded by the timeout.
const MAX_RETRY_SLEEP_BUDGET: Duration = Duration::from_secs(120);
/// Default TTL for live format-ladder downgrades so a transient
/// gateway schema rejection does not permanently lock a long-lived
/// client out of stricter schema rungs.
const DEFAULT_LADDER_TTL: Duration = Duration::from_secs(3600);
const RETRYABLE_STATUSES: [u16; 5] = [429, 500, 502, 503, 504];

#[derive(Clone, Debug, Default)]
struct LadderState {
    seeded: HashMap<String, u8>,
    live: HashMap<(String, String), (u8, Instant)>,
}

/// Replace every occurrence of the resolved secret value (only
/// when at least 8 chars, so short strings cannot deface text)
/// with a redaction marker, after name-based `scrub`.
pub fn redact_secret_value(text: &str, secret: Option<&str>) -> String {
    match secret {
        Some(value) if value.len() >= 8 => text.replace(value, "«redacted»"),
        _ => text.to_string(),
    }
}

fn clean_error_text(text: &str, secret: Option<&str>) -> String {
    redact_secret_value(&scrub(text), secret)
}

/// Buffered chat client; tests substitute scripted fakes.
pub trait ChatClient {
    /// One buffered completion. `cancel` is caller-owned: `Some`
    /// makes backoff sleeps and between-attempt checks cancellable.
    fn complete(
        &self,
        request: ChatRequest,
        cancel: Option<CancellationToken>,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = CaduceusResult<ChatResponse>> + Send + '_>,
    >;
}

/// Always-unavailable client for wiring seams (no base URL):
/// every call fails as the terminal not-configured shape.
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

pub struct ReqwestChatClient {
    base_url: Url,
    api_key: Option<String>,
    http: reqwest::Client,
    max_retries: usize,
    base_delay: Duration,
    retry_sleep_budget: Duration,
    /// Per-model seed and `(model, schema_name)` live ladder level
    /// (0 strict, 1 non-strict, 2 json_object, 3 text) with TTL.
    ladder: Mutex<LadderState>,
    ladder_ttl: Duration,
    /// HTTP sends by this client (retries and downgrade resends
    /// included); probe budgets from this counter's delta.
    sends: AtomicU64,
    /// SplitMix64 jitter state, seeded per client; `with_jitter_seed`
    /// pins it for deterministic tests. No entropy requirement.
    jitter_state: AtomicU64,
}

/// Ladder format-order version, part of the capability-row key:
/// bumped when ladder tier order/meaning changes, invalidating
/// persisted rows. Never confused with `ENGINE_VERSION`.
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

/// Gateway-base validation shared by client construction and
/// sandbox config load: http/https (http only for loopback, private,
/// link-local, single-label, or suffix hosts), no userinfo, no
/// query/fragment, and the path must not end with
/// `/chat/completions` (trim-then-suffix). Reasons never echo user material.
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
            // Never interpolate raw input into the reason.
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
    /// Build from the config seam; `base_url` is validated here:
    /// http or https, no userinfo, no query/fragment.
    pub fn new(llm: &LlmConfig, request_timeout: Duration) -> CaduceusResult<Self> {
        // An unset base_url is a terminal not-configured fault,
        // never implicit egress to a third-party origin.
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
            ladder: Mutex::new(LadderState::default()),
            ladder_ttl: DEFAULT_LADDER_TTL,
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

    #[doc(hidden)]
    pub fn with_max_retries(mut self, max_retries: usize) -> Self {
        self.max_retries = max_retries;
        self
    }

    pub fn with_base_delay(mut self, base_delay: Duration) -> Self {
        self.base_delay = base_delay;
        self
    }

    #[doc(hidden)]
    pub fn with_retry_sleep_budget(mut self, budget: Duration) -> Self {
        self.retry_sleep_budget = budget;
        self
    }

    #[doc(hidden)]
    pub fn with_ladder_ttl(mut self, ttl: Duration) -> Self {
        self.ladder_ttl = ttl;
        self
    }

    /// Test seam: pin jitter for deterministic backoff sequences.
    #[cfg(feature = "test-seams")]
    pub fn with_jitter_seed(self, seed: u64) -> Self {
        self.jitter_state.store(seed, Ordering::SeqCst);
        self
    }

    /// Test seam: the backoff delay this client would sleep after
    /// retry `retry_index`, given an optional `Retry-After`.
    #[cfg(feature = "test-seams")]
    pub fn retry_delay_for_tests(
        &self,
        retry_index: usize,
        retry_after: Option<Duration>,
    ) -> Duration {
        self.backoff(retry_index, retry_after)
    }

    /// HTTP sends so far (first attempts, retries, downgrades).
    /// The probe budgets in this unit, never usage aggregates.
    pub fn send_count(&self) -> u64 {
        self.sends.load(Ordering::SeqCst)
    }

    /// Seed `model`'s ladder baseline, clamped to the text rung,
    /// clearing any stale live bumps for `model`.
    pub fn seed_model_level(&self, model: &str, level: u8) {
        if let Ok(mut state) = self.ladder.lock() {
            let clamped = level.min(3);
            if clamped == 0 {
                state.seeded.remove(model);
            } else {
                state.seeded.insert(model.to_string(), clamped);
            }
            state.live.retain(|(m, _), _| m != model);
        }
    }

    /// Current ladder level for `model` (0 when unseeded and no
    /// active live bumps). A bump during a tier call means the
    /// gateway rejected that shape.
    pub fn model_ladder_level(&self, model: &str) -> u8 {
        self.ladder_level_for_model(model)
    }

    fn endpoint(&self) -> Url {
        let mut url = self.base_url.clone();
        let path = format!("{}/chat/completions", url.path().trim_end_matches('/'));
        url.set_path(&path);
        url.set_query(None);
        url
    }

    fn schema_name_of(format: &ResponseFormat) -> Option<&str> {
        match format {
            ResponseFormat::JsonSchemaStrict { name, .. }
            | ResponseFormat::JsonSchema { name, .. } => Some(name.as_str()),
            _ => None,
        }
    }

    fn ladder_level_for_model(&self, model: &str) -> u8 {
        let Ok(mut state) = self.ladder.lock() else {
            return 0;
        };
        let now = Instant::now();
        state.live.retain(|_, (_, expires_at)| *expires_at > now);
        let base = state.seeded.get(model).copied().unwrap_or(0);
        let live_max = state
            .live
            .iter()
            .filter(|((m, _), _)| m == model)
            .map(|(_, (lvl, _))| *lvl)
            .max()
            .unwrap_or(0);
        base.max(live_max)
    }

    fn ladder_level_for_schema(&self, model: &str, schema_name: &str) -> u8 {
        let Ok(mut state) = self.ladder.lock() else {
            return 0;
        };
        let now = Instant::now();
        state.live.retain(|_, (_, expires_at)| *expires_at > now);
        let base = state.seeded.get(model).copied().unwrap_or(0);
        let live = state
            .live
            .get(&(model.to_string(), schema_name.to_string()))
            .map(|(lvl, _)| *lvl)
            .unwrap_or(0);
        base.max(live)
    }

    fn live_ladder_entry(&self, model: &str, schema_name: &str) -> Option<(u8, Instant)> {
        let Ok(mut state) = self.ladder.lock() else {
            return None;
        };
        let now = Instant::now();
        state.live.retain(|_, (_, expires_at)| *expires_at > now);
        state
            .live
            .get(&(model.to_string(), schema_name.to_string()))
            .copied()
    }

    fn bump_ladder_to(&self, model: &str, schema_name: &str, target: u8) {
        if let Ok(mut state) = self.ladder.lock() {
            let now = Instant::now();
            state.live.retain(|_, (_, expires_at)| *expires_at > now);
            let expires_at = now + self.ladder_ttl;
            let key = (model.to_string(), schema_name.to_string());
            let entry = state.live.entry(key).or_insert((0, expires_at));
            entry.0 = entry.0.max(target.min(3));
            entry.1 = expires_at;
        }
    }

    fn rollback_failed_walk(&self, model: &str, schema_name: &str, prior: Option<(u8, Instant)>) {
        if let Ok(mut state) = self.ladder.lock() {
            let key = (model.to_string(), schema_name.to_string());
            if state.live.get(&key).is_some_and(|(lvl, _)| *lvl >= 3) {
                match prior {
                    Some(prev) => {
                        state.live.insert(key, prev);
                    }
                    None => {
                        state.live.remove(&key);
                    }
                }
            }
        }
    }

    /// Apply the cached ladder level; non-schema requests pass through.
    fn effective_format(&self, model: &str, requested: &ResponseFormat) -> ResponseFormat {
        let Some(schema_name) = Self::schema_name_of(requested) else {
            return requested.clone();
        };
        let level = self.ladder_level_for_schema(model, schema_name);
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

    // SplitMix64 jitter source; consecutive outputs are uncorrelated.
    fn next_jitter(&self) -> u64 {
        let mut z = self
            .jitter_state
            .fetch_add(0x9E37_79B9_7F4A_7C15, Ordering::SeqCst)
            .wrapping_add(0x9E37_79B9_7F4A_7C15);
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// Equal-jitter exponential backoff: nominal delay doubles per
    /// retry (capped at [`MAX_RETRY_DELAY`]); actual wait is uniform
    /// in `[nominal/2, nominal]`. A server `Retry-After` floors the
    /// wait up to [`MAX_RETRY_DELAY`] (the hard per-retry cap).
    fn backoff(&self, retry_index: usize, retry_after: Option<Duration>) -> Duration {
        let factor = 1u32.checked_shl(retry_index as u32).unwrap_or(u32::MAX);
        let nominal = self.base_delay.saturating_mul(factor).min(MAX_RETRY_DELAY);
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

    // One HTTP attempt: `Ok` parsed response, `Err(Retryable)`
    // transient, `Err(Downgrade)` schema-shaped 400, `Err(Terminal)` final.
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
        // Count immediately before the send: serialisation failures
        // above never reached the wire and must not count.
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
                            // 413: deterministic oversized body — terminal, never requeued.
                            status: 413,
                            message: "response body exceeded the 2 MiB cap".to_string(),
                        }),
                        // Mid-body transport drop: retryable like a
                        // send-stage failure, never terminal.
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
            // Refusal-shaped error: terminal typed refusal, never a
            // ladder downgrade (which would poison the per-model cache).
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
            if is_context_length_400_body(&error_body) {
                let mut message = self.error_message(&error_body);
                // Keep a matching marker even when error_message truncates a huge body.
                if !is_context_length_400_str(&message) {
                    const PREFIX: &str = "context_length_exceeded: ";
                    let mut end = 512usize.saturating_sub(PREFIX.len()).min(message.len());
                    while !message.is_char_boundary(end) {
                        end -= 1;
                    }
                    message = format!("{PREFIX}{}", &message[..end]);
                }
                return Err(SendOutcome::Terminal(CaduceusError::LlmApi {
                    status: 400,
                    message,
                }));
            }
        }
        if status_code == 400 && is_format_rejection_400(&error_body) {
            if let Some(schema_name) = requested_format
                .as_ref()
                .and_then(Self::schema_name_of)
                .filter(|name| self.ladder_level_for_schema(&request.model, name) < 3)
            {
                // Raise only past the rung this send used.
                self.bump_ladder_to(&request.model, schema_name, rung_used + 1);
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
        status: u16,
        retry_after: Option<Duration>,
    },
    Downgrade,
    Terminal(CaduceusError),
}

const CONTEXT_LENGTH_NEEDLES: &[&str] = &[
    "context_length_exceeded",
    "maximum context length",
    "context length exceeded",
    "context limit exceeded",
    "context size exceeded",
    "context window exceeded",
    "exceeds the context window",
    "exceeds context window",
    "exceeded the context window",
    "exceeds maximum context",
    "exceeds the model's context",
    "exceeds the available context size",
    "exceeds max_model_len",
    "greater than max_model_len",
    "prompt is too long",
    "input is too long",
    "maximum prompt length",
    "input length exceeds",
    "prompt exceeds",
    "too many tokens",
    "token count exceeds",
    "exceeds the maximum number of tokens",
    "reduce the length of the messages",
];

pub fn is_context_length_400_str(message: &str) -> bool {
    let lowered = message.to_ascii_lowercase();
    CONTEXT_LENGTH_NEEDLES
        .iter()
        .any(|needle| lowered.contains(needle))
}

pub fn is_context_length_400_body(body: &[u8]) -> bool {
    if body.is_empty() {
        return false;
    }
    let code_matches = serde_json::from_slice::<serde_json::Value>(body)
        .ok()
        .and_then(|json| {
            json.get("error")
                .and_then(|err| err.get("code"))
                .and_then(serde_json::Value::as_str)
                .map(|code| code.eq_ignore_ascii_case("context_length_exceeded"))
        })
        .unwrap_or(false);
    code_matches || is_context_length_400_str(&String::from_utf8_lossy(body))
}

pub fn is_context_length_error(err: &CaduceusError) -> bool {
    matches!(
        err,
        CaduceusError::LlmApi {
            status: 400,
            message
        } if is_context_length_400_str(message)
    )
}

/// True when an HTTP 400 body signals a `response_format` /
/// `json_schema` / structured-output rejection (not unrelated
/// errors such as context-length limits, invalid tool arguments,
/// or unknown models).
fn is_format_rejection_400(body: &[u8]) -> bool {
    if body.is_empty() {
        return false;
    }
    let param_is_format = serde_json::from_slice::<serde_json::Value>(body)
        .ok()
        .and_then(|json| {
            json.get("error")
                .and_then(|err| err.get("param"))
                .and_then(serde_json::Value::as_str)
                .map(str::to_ascii_lowercase)
        })
        .is_some_and(|p| matches!(p.as_str(), "response_format" | "json_schema" | "schema"));
    if param_is_format {
        return true;
    }
    let lower = String::from_utf8_lossy(body).to_ascii_lowercase();
    const FORMAT_NEEDLES: &[&str] = &[
        "response_format",
        "json_schema",
        "json_object",
        "structured output",
        "structured_output",
        "additionalproperties",
        "strict mode",
        "strict schema",
        "strict: true",
        "strict=true",
        "invalid schema",
        "unsupported schema",
        "schema is not",
        "json schema",
    ];
    FORMAT_NEEDLES.iter().any(|needle| lower.contains(needle))
}

fn parse_retry_after(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    let value = headers.get(reqwest::header::RETRY_AFTER)?;
    let text = value.to_str().ok()?.trim();
    parse_retry_after_at(text, chrono::Utc::now())
}

fn parse_retry_after_at(text: &str, now: chrono::DateTime<chrono::Utc>) -> Option<Duration> {
    if let Ok(seconds) = text.parse::<u64>() {
        return Some(Duration::from_secs(seconds));
    }
    // RFC 9110 §5.6.7 HTTP-date: IMF-fixdate (RFC 2822 subset),
    // plus obsolete RFC 850 and ANSI C asctime forms.
    let target = chrono::DateTime::parse_from_rfc2822(text)
        .map(|dt| dt.with_timezone(&chrono::Utc))
        .ok()
        .or_else(|| {
            chrono::NaiveDateTime::parse_from_str(text, "%A, %d-%b-%y %H:%M:%S GMT")
                .or_else(|_| chrono::NaiveDateTime::parse_from_str(text, "%a %b %e %H:%M:%S %Y"))
                .ok()
                .map(|naive| naive.and_utc())
        })?;
    Some((target - now).to_std().unwrap_or(Duration::ZERO))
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
    // Raw JSON values so one malformed entry (missing/null id or
    // missing function.name) is isolated instead of failing the
    // entire response.
    #[serde(default)]
    tool_calls: Option<Vec<serde_json::Value>>,
    #[serde(flatten)]
    extra: serde_json::Map<String, serde_json::Value>,
}

fn parse_wire_tool_call(raw: serde_json::Value) -> Option<ToolCall> {
    let obj = raw.as_object()?;
    let id = match obj.get("id") {
        None | Some(serde_json::Value::Null) => String::new(),
        Some(serde_json::Value::String(s)) => s.clone(),
        _ => return None,
    };
    let func = obj.get("function")?.as_object()?;
    let name = func
        .get("name")
        .and_then(serde_json::Value::as_str)
        .filter(|s| !s.trim().is_empty())?
        .to_string();
    let arguments = match func.get("arguments") {
        None | Some(serde_json::Value::Null) => String::new(),
        Some(serde_json::Value::String(s)) => s.clone(),
        _ => return None,
    };
    Some(ToolCall {
        id,
        name,
        arguments,
    })
}

/// Tolerant usage extraction (usage is advisory): only JSON-number
/// fields count; no numeric field yields `None`, never a response
/// parse failure. Legs derive under the subset convention (prompt
/// inclusive of cache subsets; reasoning inside completion), with
/// `provider_total` as reconciliation witness; cost witnesses
/// convert once to integer micro-USD here.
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
        // Bounded conversion: a finite-but-astronomical value reads
        // as absent, never saturates to `u64::MAX`.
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
                (Some(prompt), Some(completion))
                    if prompt.is_finite()
                        && prompt >= 0.0
                        && completion.is_finite()
                        && completion >= 0.0 =>
                {
                    dollars_to_micro(prompt + completion)
                }
                _ => None,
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
    // Conditional completeness: see `legs_complete` / `reported_legs_sum`.
    usage.legs_complete = usage
        .total_tokens
        .is_some_and(|total| usage.reported_legs_sum() == total)
        || (usage.all_legs_reported() && output_reconciled && usage.total_tokens.is_none());
    // Stamp absent-leg codes at this seam, where provider shapes
    // are in hand. Non-empty reasons do not imply incompleteness
    // under conditional completeness. Visibility only.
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
    // Accumulate by id: first-seen order wins, repeats concatenate
    // args. An empty id carries no identity and a name change means
    // a distinct call reusing the id — merging either would fuse
    // separate calls into one garbled invocation.
    let mut tool_calls: Vec<ToolCall> = Vec::new();
    for raw_call in choice.message.tool_calls.unwrap_or_default() {
        let Some(call) = parse_wire_tool_call(raw_call) else {
            continue;
        };
        match tool_calls.iter_mut().find(|existing| {
            !call.id.is_empty() && existing.id == call.id && existing.name == call.name
        }) {
            Some(existing) => existing.arguments.push_str(&call.arguments),
            None => tool_calls.push(call),
        }
    }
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
        // The ladder maps the caller's requested format; recompute
        // per attempt so a mid-loop downgrade is picked up at once.
        let requested_format = request.response_format.clone();
        let schema_name = requested_format
            .as_ref()
            .and_then(Self::schema_name_of)
            .map(str::to_string);
        let prior_live = schema_name
            .as_deref()
            .and_then(|name| self.live_ladder_entry(&request.model, name));
        let mut downgraded_in_call = false;
        let mut retries_left = self.max_retries;
        let mut retry_index = 0usize;
        let mut slept = Duration::ZERO;
        // Attempts for this `complete()` call (retries + downgrade
        // resends), counted per iteration before `send_once`.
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
                // A non-strict request at ladder 0 already occupies
                // rung 1, so its 400 must raise past rung 1 at once.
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
                    // Attempts and slept backoff stamp onto the response
                    // here, from the existing accumulators.
                    response.http_attempts = attempts;
                    response.retry_sleep_ms = u64::try_from(slept.as_millis()).unwrap_or(u64::MAX);
                    return Ok(response);
                }
                Err(SendOutcome::Downgrade) => {
                    downgraded_in_call = true;
                    continue;
                }
                Err(SendOutcome::Retryable {
                    status,
                    retry_after,
                }) => {
                    let delay = self.backoff(retry_index, retry_after);
                    // Exhausted when retries are spent or the next sleep
                    // would exceed the cumulative budget. Status 0 here
                    // is transport exhaustion, surfaced as 503 (infrastructure).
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
                Err(SendOutcome::Terminal(err)) => {
                    // If a downgrade walk failed all the way down through
                    // plain Text with 400, response_format was not the cause;
                    // roll back the live bump so the schema is not locked at 3.
                    if downgraded_in_call
                        && matches!(err, CaduceusError::LlmApi { status: 400, .. })
                    {
                        if let Some(name) = schema_name.as_deref() {
                            self.rollback_failed_walk(&request.model, name, prior_live);
                        }
                    }
                    return Err(err);
                }
            }
        }
    }
}
