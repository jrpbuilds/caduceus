//! Bounded catalog fetch: transient retry, throttle, sync shim.

use std::collections::BTreeMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use super::catalog::{models_url, parse_gateway_catalog, GatewayCatalog};
use crate::infra::config::UsdRates;
use crate::infra::error::{CaduceusError, CaduceusResult};

/// Bounded fetch: total timeout and body cap for the catalog read
/// (the catalog is small; completions' retry ladder does not apply).
pub(super) const FETCH_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_CATALOG_BYTES: u64 = 8 * 1024 * 1024;

/// Failed-refresh throttle: a down gateway must not be hammered
/// once per poll forever. A success clears it via the freshened cache age.
const RETRY_NOT_BEFORE_SECS: u64 = 3600;

static LAST_FAILED_ATTEMPT: Mutex<Option<Instant>> = Mutex::new(None);

/// Failure class: transport and 429/5xx are transient candidates
/// for the bounded retry; everything else (other 4xx, parse, size
/// cap, client construction) fails this load immediately.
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

/// Bounded retry: at most this many attempts with short fixed
/// backoff, the whole sequence capped by an explicit total budget
/// (`timeout * attempts + backoff sum`) so retries cannot multiply
/// worst-case start delay. Only transient failures retry.
const FETCH_MAX_ATTEMPTS: usize = 3;
const FETCH_RETRY_BACKOFFS: &[Duration] = &[Duration::from_secs(1), Duration::from_secs(2)];

/// GET the catalog with the chat client's discipline: same Bearer
/// key (scrub-registered here; idempotent), redirects never
/// followed, bounded body, short timeout, bounded transient retry.
/// The keyed `/v1/models` shape only; the keyless catalog is not probed.
pub async fn fetch_pricing_cards(
    base_url: &str,
    api_key: Option<&str>,
    timeout: Duration,
) -> CaduceusResult<BTreeMap<String, UsdRates>> {
    fetch_gateway_catalog_with_backoffs(base_url, api_key, timeout, FETCH_RETRY_BACKOFFS)
        .await
        .map(|catalog| catalog.pricing)
}

pub async fn fetch_gateway_catalog(
    base_url: &str,
    api_key: Option<&str>,
    timeout: Duration,
) -> CaduceusResult<GatewayCatalog> {
    fetch_gateway_catalog_with_backoffs(base_url, api_key, timeout, FETCH_RETRY_BACKOFFS).await
}

#[cfg(feature = "test-seams")]
#[doc(hidden)]
pub async fn fetch_pricing_cards_with_backoffs_for_tests(
    base_url: &str,
    api_key: Option<&str>,
    timeout: Duration,
    backoffs: &[Duration],
) -> CaduceusResult<BTreeMap<String, UsdRates>> {
    fetch_gateway_catalog_with_backoffs(base_url, api_key, timeout, backoffs)
        .await
        .map(|catalog| catalog.pricing)
}

async fn fetch_gateway_catalog_with_backoffs(
    base_url: &str,
    api_key: Option<&str>,
    timeout: Duration,
    backoffs: &[Duration],
) -> CaduceusResult<GatewayCatalog> {
    // Never attach the Bearer key to a base URL the gateway policy
    // would refuse; reasons stay static (no raw input echoed).
    crate::llm::client::validate_gateway_base_url(base_url).map_err(|reason| {
        CaduceusError::Other(format!(
            "pricing fetch: refusing unvalidated gateway base URL: {reason}"
        ))
    })?;
    if let Some(key) = api_key {
        crate::infra::error::register_secret_value(key);
    }
    let backoff_total: Duration = backoffs.iter().copied().sum();
    let total_budget = timeout * FETCH_MAX_ATTEMPTS as u32 + backoff_total;
    let deadline = Instant::now() + total_budget;
    let mut last_err: Option<FetchAttemptError> = None;
    for attempt in 0..FETCH_MAX_ATTEMPTS {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        match fetch_gateway_catalog_once(base_url, api_key, timeout.min(remaining)).await {
            Ok(catalog) => return Ok(catalog),
            Err(FetchAttemptError::Fatal(msg)) => {
                return Err(CaduceusError::Other(msg));
            }
            Err(err @ FetchAttemptError::Retryable(_)) => {
                let exhausted = attempt + 1 >= FETCH_MAX_ATTEMPTS;
                last_err = Some(err);
                if exhausted {
                    break;
                }
                let Some(&backoff) = backoffs.get(attempt).or_else(|| backoffs.last()) else {
                    break;
                };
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

async fn fetch_gateway_catalog_once(
    base_url: &str,
    api_key: Option<&str>,
    timeout: Duration,
) -> Result<GatewayCatalog, FetchAttemptError> {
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
    Ok(parse_gateway_catalog(&payload))
}

pub(crate) fn refresh_throttled() -> bool {
    let guard = LAST_FAILED_ATTEMPT
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    matches!(*guard, Some(at) if at.elapsed() < Duration::from_secs(RETRY_NOT_BEFORE_SECS))
}

#[cfg(feature = "test-seams")]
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

/// Sync shim for the config-load startup leg: config load is sync
/// and pre-runtime, so the async fetch runs on a scoped thread with
/// its own current-thread runtime — never nested inside a caller's
/// runtime. Same discipline as [`fetch_pricing_cards`].
pub fn fetch_pricing_cards_sync(
    base_url: &str,
    api_key: Option<&str>,
) -> CaduceusResult<BTreeMap<String, UsdRates>> {
    fetch_pricing_cards_sync_with_timeout(base_url, api_key, FETCH_TIMEOUT)
}

/// [`fetch_pricing_cards_sync`] with a caller-supplied timeout:
/// the startup leg's fetches share one budget, divided by the caller.
pub fn fetch_pricing_cards_sync_with_timeout(
    base_url: &str,
    api_key: Option<&str>,
    timeout: Duration,
) -> CaduceusResult<BTreeMap<String, UsdRates>> {
    fetch_gateway_catalog_sync_with_timeout(base_url, api_key, timeout)
        .map(|catalog| catalog.pricing)
}

pub fn fetch_gateway_catalog_sync_with_timeout(
    base_url: &str,
    api_key: Option<&str>,
    timeout: Duration,
) -> CaduceusResult<GatewayCatalog> {
    let base_url = base_url.to_string();
    let api_key = api_key.map(str::to_string);
    std::thread::scope(|scope| {
        let handle = scope.spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|err| CaduceusError::Other(format!("pricing fetch runtime: {err}")))?;
            runtime.block_on(fetch_gateway_catalog(
                &base_url,
                api_key.as_deref(),
                timeout,
            ))
        });
        handle
            .join()
            .map_err(|_| CaduceusError::Other("pricing fetch thread panicked".to_string()))?
    })
}
