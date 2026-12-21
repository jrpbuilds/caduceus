//! Bounded catalog fetch: transient retry, throttle, sync shim.

use std::collections::BTreeMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use super::catalog::{models_url, parse_pricing_cards};
use crate::infra::config::UsdRates;
use crate::infra::error::{CaduceusError, CaduceusResult};

/// Bounded fetch: total timeout and body cap for the catalog
/// read (the catalog is small; completions' longer timeouts and
/// retry ladder do not apply to a background refresh).
pub(super) const FETCH_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_CATALOG_BYTES: u64 = 8 * 1024 * 1024;

/// Process-wide failed-refresh throttle: after a failed attempt
/// the next tick-driven retry waits this long (a down gateway
/// must not be hammered once per poll forever). Success clears
/// it implicitly via the freshened cache age.
const RETRY_NOT_BEFORE_SECS: u64 = 3600;

static LAST_FAILED_ATTEMPT: Mutex<Option<Instant>> = Mutex::new(None);

/// One fetch attempt's failure class (#831): transport and
/// 429/5xx failures are transient-blip candidates for the
/// bounded retry; everything else (other 4xx, parse, size
/// cap, client construction) is permanent for this load.
enum FetchAttemptError {
    Retryable(String),
    Fatal(String),
}

impl FetchAttemptError {
    fn into_caduceus(self) -> CaduceusError {
        match self {
            FetchAttemptError::Retryable(msg) | FetchAttemptError::Fatal(msg) => {
                CaduceusError::Other(msg)
            }
        }
    }
}

async fn read_capped(
    mut response: reqwest::Response,
    cap: u64,
) -> Result<Vec<u8>, FetchAttemptError> {
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|err| FetchAttemptError::Retryable(format!("pricing fetch body: {err}")))?
    {
        if (body.len() as u64).saturating_add(chunk.len() as u64) > cap {
            return Err(FetchAttemptError::Fatal(
                "pricing catalog response exceeds size cap".to_string(),
            ));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// Bounded startup-fetch retry (#831): at most this many
/// attempts, with short fixed backoff between them, and the
/// whole sequence capped by an explicit total budget
/// (`timeout * attempts + backoff sum`) so retries can never
/// multiply worst-case daemon/doctor start delay beyond the
/// stated bound. Only transient failures retry (send/transport
/// errors, HTTP 429/5xx); permanent ones fail immediately.
const FETCH_MAX_ATTEMPTS: usize = 3;
const FETCH_RETRY_BACKOFF_SECS: &[u64] = &[1, 2];

/// GET the models catalog with the chat client's discipline:
/// same Bearer key (scrub-registered at client construction in
/// the daemon paths that build one; registration is idempotent
/// and re-done here), redirects never followed, bounded body,
/// short timeout, bounded transient retry (#831).
pub async fn fetch_pricing_cards(
    base_url: &str,
    api_key: Option<&str>,
    timeout: Duration,
) -> CaduceusResult<BTreeMap<String, UsdRates>> {
    // B10 parity with the chat client: never attach the Bearer
    // key to a base URL the gateway policy would refuse
    // (cleartext public hosts, userinfo, endpoint-as-base).
    // Reasons are static strings — no raw input echoed.
    crate::llm::client::validate_gateway_base_url(base_url).map_err(|reason| {
        CaduceusError::Other(format!(
            "pricing fetch: refusing unvalidated gateway base URL: {reason}"
        ))
    })?;
    if let Some(key) = api_key {
        crate::infra::error::register_secret_value(key);
    }
    let backoff_total: Duration = FETCH_RETRY_BACKOFF_SECS
        .iter()
        .copied()
        .map(Duration::from_secs)
        .sum();
    let total_budget = timeout * FETCH_MAX_ATTEMPTS as u32 + backoff_total;
    let deadline = Instant::now() + total_budget;
    let mut last_err: Option<FetchAttemptError> = None;
    for attempt in 0..FETCH_MAX_ATTEMPTS {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        match fetch_pricing_cards_once(base_url, api_key, timeout.min(remaining)).await {
            Ok(cards) => return Ok(cards),
            Err(FetchAttemptError::Fatal(msg)) => {
                return Err(CaduceusError::Other(msg));
            }
            Err(err @ FetchAttemptError::Retryable(_)) => {
                let exhausted = attempt + 1 >= FETCH_MAX_ATTEMPTS;
                last_err = Some(err);
                if exhausted {
                    break;
                }
                let backoff = Duration::from_secs(
                    FETCH_RETRY_BACKOFF_SECS[attempt.min(FETCH_RETRY_BACKOFF_SECS.len() - 1)],
                );
                if deadline.saturating_duration_since(Instant::now()) <= backoff {
                    break;
                }
                tokio::time::sleep(backoff).await;
            }
        }
    }
    Err(last_err
        .map(FetchAttemptError::into_caduceus)
        .unwrap_or_else(|| CaduceusError::Other("pricing fetch: attempts exhausted".to_string())))
}

async fn fetch_pricing_cards_once(
    base_url: &str,
    api_key: Option<&str>,
    timeout: Duration,
) -> Result<BTreeMap<String, UsdRates>, FetchAttemptError> {
    let http = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(
            crate::github::client::http_helpers::CONNECT_TIMEOUT_SECONDS,
        ))
        .timeout(timeout)
        .redirect(reqwest::redirect::Policy::none())
        .user_agent(format!("caduceus/{}", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|err| FetchAttemptError::Fatal(format!("pricing fetch client: {err}")))?;
    let mut request = http.get(models_url(base_url));
    if let Some(key) = api_key {
        request = request.bearer_auth(key);
    }
    let response = request
        .send()
        .await
        .map_err(|err| FetchAttemptError::Retryable(format!("pricing fetch: {err}")))?;
    let status = response.status();
    if !status.is_success() {
        let msg = format!("pricing fetch: catalog returned HTTP {status}");
        return Err(if status.as_u16() == 429 || status.is_server_error() {
            FetchAttemptError::Retryable(msg)
        } else {
            FetchAttemptError::Fatal(msg)
        });
    }
    let body = read_capped(response, MAX_CATALOG_BYTES).await?;
    let payload: serde_json::Value = serde_json::from_slice(&body)
        .map_err(|err| FetchAttemptError::Fatal(format!("pricing fetch parse: {err}")))?;
    Ok(parse_pricing_cards(&payload))
}

pub(crate) fn refresh_throttled() -> bool {
    let guard = LAST_FAILED_ATTEMPT
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    matches!(*guard, Some(at) if at.elapsed() < Duration::from_secs(RETRY_NOT_BEFORE_SECS))
}

/// Test seam (house `*_for_tests` pattern): clear the
/// failed-refresh throttle so serial refresh tests are
/// order-independent.
#[doc(hidden)]
pub fn reset_refresh_throttle_for_tests() {
    let mut guard = LAST_FAILED_ATTEMPT
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    *guard = None;
}

pub(crate) fn note_failed_attempt() {
    let mut guard = LAST_FAILED_ATTEMPT
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    *guard = Some(Instant::now());
}

/// Synchronous catalog fetch for the config-load startup leg
/// (see the resolver merge in `infra::config`): config load is
/// sync and runs pre-runtime on daemon paths, so the async
/// fetch executes on a scoped thread with its own
/// current-thread runtime — never nested inside a caller's
/// runtime. Same discipline as [`fetch_pricing_cards`].
pub fn fetch_pricing_cards_sync(
    base_url: &str,
    api_key: Option<&str>,
) -> CaduceusResult<BTreeMap<String, UsdRates>> {
    fetch_pricing_cards_sync_with_timeout(base_url, api_key, FETCH_TIMEOUT)
}

/// [`fetch_pricing_cards_sync`] with a caller-supplied
/// timeout — the startup leg's shared-budget share (#823:
/// gateway + registry fetches divide one ≤30s budget).
pub fn fetch_pricing_cards_sync_with_timeout(
    base_url: &str,
    api_key: Option<&str>,
    timeout: Duration,
) -> CaduceusResult<BTreeMap<String, UsdRates>> {
    let base_url = base_url.to_string();
    let api_key = api_key.map(str::to_string);
    std::thread::scope(|scope| {
        let handle = scope.spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|err| CaduceusError::Other(format!("pricing fetch runtime: {err}")))?;
            runtime.block_on(fetch_pricing_cards(&base_url, api_key.as_deref(), timeout))
        });
        handle
            .join()
            .map_err(|_| CaduceusError::Other("pricing fetch thread panicked".to_string()))?
    })
}
