//! Repository discovery for watched repos.
//!
//! [`discover_watched_repos`] returns either the configured repo list or the
//! user's accessible, non-archived repositories. (Label polling for the
//! ticket path was deleted in P6-2, #956.)

use std::collections::BTreeSet;

use serde::Deserialize;
use url::Url;

use crate::github::{rate_limit_from_headers, Client, Response, ACCEPT_VALUE};

// Re-exported so tests can reach the pagination helper through
// `caduceus::poll::next_url_from_link_header`.
pub use crate::github::link_header::next_url_from_link_header;
use crate::infra::config::{is_valid_repo_slug, Config};
use crate::infra::error::{CaduceusError, CaduceusResult};

/// Hard maximum pages the daemon will follow on a single paginated
/// endpoint. The contract requires an error rather than silent
/// truncation when the limit is exceeded.
pub const MAX_PAGES_PER_ENDPOINT: usize = 20;

/// Number of repositories fetched per page on `/user/repos`. The
/// contract pins the GitHub-side maximum so a single page always
/// fits the documented 100-row envelope.
pub const REPOS_PER_PAGE: u32 = 100;

/// Discover the watched repositories for the current tick. If
/// ``cfg.watched_repos`` is non-empty, return its validated
/// sorted, case-insensitively deduplicated contents without any
/// HTTP call. Otherwise, under a GitHub App credential, list
/// the App's installation repositories (the user-scoped
/// ``GET /user/repos`` endpoint rejects App credentials
/// outright, and the empty-repo bearer sends no credential at
/// all — the combination produced anonymous rate-limit 403s
/// and a discovery loop with zero repos polled). Under a
/// static token, paginate ``GET /user/repos?per_page=100
/// &sort=full_name`` until the response no longer carries a
/// ``rel="next"`` Link header, dropping archived and disabled
/// repositories, and capped at [`MAX_PAGES_PER_ENDPOINT`] pages.
///
/// Repository discovery uses the persistent HTTP cache, so repeat ticks
/// are bandwidth-friendly. The configured bypass is fully
/// deterministic — no cache lookup is attempted.
pub async fn discover_watched_repos(client: &Client, cfg: &Config) -> CaduceusResult<Vec<String>> {
    if !cfg.watched_repos.is_empty() {
        return Ok(validated_configured_repos(&cfg.watched_repos));
    }
    if let Some(repos) = client
        .github_app_accessible_repos(cfg.discovery_max_pages as usize)
        .await?
    {
        tracing::info!(
            count = repos.len(),
            "repository discovery via GitHub App installations"
        );
        return Ok(validated_configured_repos(&repos));
    }
    discover_via_api(client, cfg.discovery_max_pages as usize).await
}

fn validated_configured_repos(configured: &[String]) -> Vec<String> {
    // Per the queue schema in `src/state/queue/mod.rs`:
    // configured repositories deduplicate case-insensitively.
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut out: Vec<String> = Vec::new();
    for raw in configured {
        if !is_valid_repo_slug(raw) {
            // Configuration validation already rejected malformed
            // slugs at load time; the inner check here is a safety
            // net for callers that bypass `Config::from_raw`.
            continue;
        }
        let key = raw.to_ascii_lowercase();
        if seen.insert(key) {
            out.push(raw.clone());
        }
    }
    out.sort_by_key(|a| a.to_ascii_lowercase());
    out
}

async fn discover_via_api(client: &Client, max_pages: usize) -> CaduceusResult<Vec<String>> {
    let initial_path = format!("/user/repos?per_page={}&sort=full_name", REPOS_PER_PAGE);
    let mut next: Option<Url> = Some(client.base_url().clone().join(&initial_path).map_err(
        |err| {
            CaduceusError::Config(format!(
                "cannot join /user/repos onto api_base {}: {err}",
                client.base_url()
            ))
        },
    )?);
    let mut collected: Vec<String> = Vec::new();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut pages = 0usize;

    while let Some(url) = next.take() {
        if pages >= max_pages {
            return Err(CaduceusError::Other(format!(
                "repository discovery exceeded {max_pages} pages"
            )));
        }
        pages += 1;
        let response = client.get_url(&url, ACCEPT_VALUE).await?;
        // Rate-limit responses carry `x-ratelimit-remaining: 0` plus
        // a `x-ratelimit-reset` Unix timestamp; surface them as a
        // typed RateLimited error so the meta layer can persist the
        // observation. Non-zero `remaining` (or a 429
        // response) is observed for cadence but does not short-circuit
        // a successful page.
        if let Some(observation) = rate_limit_from_headers(&response.headers, response.status) {
            if observation.remaining == 0 {
                return Err(rate_limit_error(observation));
            }
        }
        // The response body must be a JSON array of repository
        // objects. Anything else is malformed.
        let repos: Vec<RepoObject> = serde_json::from_slice(&response.body).map_err(|err| {
            CaduceusError::Other(format!(
                "repository discovery page {pages}: JSON parse: {err}"
            ))
        })?;
        for repo in repos {
            if repo.archived || repo.disabled {
                continue;
            }
            let Some(full_name) = repo.full_name else {
                return Err(CaduceusError::Other(format!(
                    "repository discovery page {pages}: missing full_name"
                )));
            };
            if !is_valid_repo_slug(&full_name) {
                return Err(CaduceusError::Other(format!(
                    "repository discovery page {pages}: invalid slug {full_name}"
                )));
            }
            let key = full_name.to_ascii_lowercase();
            if seen.insert(key) {
                collected.push(full_name);
            }
        }
        // GitHub returns the next page URL in the Link header
        // (`<url>; rel="next"`). Absent or no rel="next" → done.
        next = parse_next_link(&response);
    }

    // Stable order so callers can diff snapshots across ticks.
    collected.sort();
    Ok(collected)
}

/// Parse the GitHub Link header and return the URL marked
/// `rel="next"` if any. The header looks like
/// `<https://api.github.com/...?page=2>; rel="next", <...>; rel="last"`.
fn parse_next_link(response: &Response) -> Option<Url> {
    use reqwest::header::LINK;
    let header = response.headers.get(LINK)?.to_str().ok()?;
    next_url_from_link_header(header).and_then(|raw| Url::parse(&raw).ok())
}

/// Translate a [`crate::github::RateLimitInfo`] into the
/// typed `CaduceusError::RateLimited` variant the daemon's
/// outer loop recognises. Only a `remaining == 0` observation
/// (or a 429) is treated as exhausted; other responses carry
/// the headers for observation but proceed normally.
fn rate_limit_error(observation: crate::github::RateLimitInfo) -> CaduceusError {
    if observation.remaining != 0 {
        return CaduceusError::Other(format!(
            "rate_limit_error called with remaining={} (not exhausted)",
            observation.remaining
        ));
    }
    let now = chrono::Utc::now().timestamp();
    let reset_at = (observation.reset_at_unix.saturating_sub(now)).max(0) as u64;
    CaduceusError::RateLimited {
        reset_at,
        remaining: observation.remaining,
        limit: observation.limit,
    }
}

/// One row of the GitHub `/user/repos` payload. We deliberately
/// decode only the fields the discovery loop needs; unknown
/// fields are silently ignored so the daemon does not break on
/// benign schema additions.
#[derive(Debug, Deserialize)]
struct RepoObject {
    full_name: Option<String>,
    #[serde(default)]
    archived: bool,
    #[serde(default)]
    disabled: bool,
}
