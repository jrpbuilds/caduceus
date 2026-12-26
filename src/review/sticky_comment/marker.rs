//! Sticky-marker identity and bounded marker-search scans:
//! exact-generation targets search last-page-first and `Latest`
//! walks the `Link` chain, enforcing same-origin links, cycle
//! detection, and a defensive page ceiling.

use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, OnceLock};

use serde::Deserialize;
use url::Url;

use crate::github::issue::COMMENTS_PER_PAGE;
use crate::github::link_header::{last_url_from_link_header, next_url_from_link_header};
use crate::github::{Client, Response, ACCEPT_VALUE};
use crate::infra::error::{CaduceusError, CaduceusResult};

// ---------------------------------------------------------------------------
// Constants
// ---------------------------------------------------------------------------

/// The one-per-PR auto-review marker. Hidden HTML comment,
/// no run id — exactly one sticky comment per PR, not per run, so
/// marker adoption works across runs. Pre- publications carry this
/// UNTAGGED form; new publications carry the generation tag
/// ([`marker_for_generation`]) and parse as generation N (untagged
/// legacy comments parse as generation 0).
pub const REVIEW_MARKER: &str = "<!-- caduceus-auto-review -->";

/// Generation-tagged marker: `<!-- caduceus-auto-review
/// gen=N -->`. New publications always carry the tag; update-mode
/// PATCHes rewrite the body whole, so the tag advances for free.
/// Pre- comments carry the untagged marker and parse as gen 0.
pub fn marker_for_generation(generation: u64) -> String {
    format!("<!-- caduceus-auto-review gen={generation} -->")
}

/// Generation-tagged marker for the hybrid mode's notify lane
/// (`update_notify_on_change`): `<!-- caduceus-auto-review-notify
/// gen=N -->`. Distinct from the sticky marker so the notify
/// lane's gen-exact adoption can tell its own comments apart
/// from the sticky carrying the same generation's body — with
/// one shared marker, the sticky (older comment) would always
/// win the gen-exact search and a crashed notify create would
/// look done. The sticky `Latest` scan skips bodies carrying
/// this marker (see [`REVIEW_MARKER_PREFIX`] note below).
pub fn notify_marker_for_generation(generation: u64) -> String {
    format!("<!-- caduceus-auto-review-notify gen={generation} -->")
}

/// Pagination cap for the rerun listener's comment scan (its
/// own budget guard). Sticky marker scans use the higher
/// defensive ceiling [`MAX_MARKER_PAGES`] so long-lived PRs do
/// not wedge at 20 pages while still bounding hostile pagination.
pub const STICKY_MARKER_SEARCH_MAX_PAGES: usize = 20;

/// Defensive page ceiling for sticky-marker scans (`Latest`,
/// exact-generation `rel="last"`, and `rel="next"` fallback).
const MAX_MARKER_PAGES: u32 = 200;

/// Bound on cached `(api_base, auth_discriminant) -> login`
/// entries for static/PAT identity lookups.
const STATIC_LOGIN_CACHE_MAX_ENTRIES: usize = 256;

/// The marker prefix shared by the untagged legacy marker
/// ([`REVIEW_MARKER`]) and every generation-tagged marker
/// ([`marker_for_generation`]). The scan matches on this prefix so a
/// tagged comment remains discoverable.
pub(super) const REVIEW_MARKER_PREFIX: &str = "<!-- caduceus-auto-review";

/// Prefix of the hybrid notify-lane marker
/// ([`notify_marker_for_generation`]). The sticky `Latest` scan
/// skips bodies carrying it: a notify comment is history, never
/// the adoptable sticky, even though the text contains
/// [`REVIEW_MARKER_PREFIX`] as a substring.
const NOTIFY_MARKER_PREFIX: &str = "<!-- caduceus-auto-review-notify";

// Marker search (capped pagination)
// ---------------------------------------------------------------------------

/// One comment row from `/issues/{n}/comments` — only the fields the
/// marker scan needs.
#[derive(Debug, Deserialize)]
struct MarkerCommentWire {
    id: u64,
    body: Option<String>,
    #[serde(default)]
    user: Option<MarkerUserWire>,
}

#[derive(Debug, Deserialize)]
pub(super) struct MarkerUserWire {
    #[serde(default)]
    pub(super) login: String,
}

/// Publishing-identity filter for sticky adoption: under App
/// auth only the bot's own comments are adoptable; under
/// static/PAT auth only the authenticated user's own comments
/// are adoptable (preventing third-party commenters from forging
/// a marker to DoS publication). `AnyAuthor` applies only when
/// unauthenticated or when `/user` is unavailable for the token.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AdoptionIdentity {
    /// Unauthenticated publisher (or `/user`-unavailable
    /// fallback): adopt by marker only.
    AnyAuthor,
    /// App publisher: adopt only this bot login's comments.
    BotOnly(String),
    /// Static/PAT publisher: adopt only this authenticated
    /// user's comments (ASCII case-insensitive).
    UserOnly(String),
}

impl AdoptionIdentity {
    /// Whether a comment authored by `login` may be adopted.
    /// Unprovable authorship (`None` or empty) fails closed
    /// under `BotOnly` and `UserOnly`.
    pub fn allows_author(&self, login: Option<&str>) -> bool {
        match self {
            AdoptionIdentity::AnyAuthor => true,
            AdoptionIdentity::BotOnly(expected) | AdoptionIdentity::UserOnly(expected) => {
                !expected.is_empty()
                    && login.is_some_and(|author| author.eq_ignore_ascii_case(expected))
            }
        }
    }
}

fn static_login_cache() -> &'static Mutex<HashMap<(String, String), String>> {
    static CACHE: OnceLock<Mutex<HashMap<(String, String), String>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

async fn resolve_static_user_login(client: &Client) -> CaduceusResult<Option<String>> {
    let key = (
        client.base_url().as_str().to_string(),
        client.cache_auth_discriminant().to_string(),
    );
    let cached = static_login_cache()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(&key)
        .cloned();
    if let Some(login) = cached {
        return Ok(Some(login));
    }
    let response = match client.get("/user", ACCEPT_VALUE).await {
        Ok(resp) => resp,
        Err(CaduceusError::GitHubApi {
            status: status @ (403 | 404),
            ..
        }) => {
            tracing::warn!(
                status,
                "authenticated user lookup unavailable; falling back to unfiltered adoption"
            );
            return Ok(None);
        }
        Err(err) => return Err(err),
    };
    let wire: MarkerUserWire = serde_json::from_slice(&response.body).map_err(|err| {
        CaduceusError::Other(format!("authenticated user lookup JSON parse: {err}"))
    })?;
    let login = wire.login.trim().to_string();
    if login.is_empty() {
        return Err(CaduceusError::Other(
            "authenticated user lookup: response missing login".to_string(),
        ));
    }
    {
        let mut cache = static_login_cache()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if cache.len() >= STATIC_LOGIN_CACHE_MAX_ENTRIES {
            cache.clear();
        }
        cache.insert(key, login.clone());
    }
    Ok(Some(login))
}

/// Resolve the adoption identity for `client`: App credentials
/// resolve via [`Client::bot_login`], static/PAT credentials
/// resolve once via cached `GET /user`, and unauthenticated
/// clients return [`AdoptionIdentity::AnyAuthor`].
pub async fn resolve_adoption_identity(client: &Client) -> CaduceusResult<AdoptionIdentity> {
    if let Some(login) = client.bot_login().await? {
        return Ok(AdoptionIdentity::BotOnly(login));
    }
    if client.token().is_none() {
        return Ok(AdoptionIdentity::AnyAuthor);
    }
    match resolve_static_user_login(client).await? {
        Some(login) => Ok(AdoptionIdentity::UserOnly(login)),
        None => Ok(AdoptionIdentity::AnyAuthor),
    }
}

/// What the marker scan is looking for.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MarkerTarget {
    /// Adopt the marker-bearing comment with the HIGHEST generation
    /// tag (untagged = 0). First-seen wins on ties. Used by update
    /// mode (crash-heal / gone-state A): with N marker comments on a
    /// PR, "the sticky comment" is the latest generation.
    /// Notify-lane comments ([`notify_marker_for_generation`]) are
    /// never adopted here.
    Latest,
    /// The comment carrying exactly `gen=N`. Searched
    /// last-page-first (the newest generation sits at the end of
    /// the chronological list). Used by new_comment mode:
    /// exactly-once per generation.
    Generation(u64),
    /// The hybrid notify-lane comment carrying exactly
    /// `gen=N` under the notify marker. Same search shape as
    /// [`MarkerTarget::Generation`].
    NotifyGeneration(u64),
}

/// Parse the generation tag out of a marker-bearing body: the digits
/// after the first ` gen=` following the marker prefix. The untagged
/// legacy marker ([`REVIEW_MARKER`]) and any malformed tag parse as
/// generation 0.
fn marker_generation(body: &str) -> u64 {
    let Some(start) = body.find(REVIEW_MARKER_PREFIX) else {
        return 0;
    };
    let rest = &body[start + REVIEW_MARKER_PREFIX.len()..];
    let Some(after_tag) = rest.strip_prefix(" gen=") else {
        return 0;
    };
    let digits: String = after_tag
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    digits.parse().unwrap_or(0)
}

/// Find the existing sticky comment's id by scanning the PR's comment
/// list for the caduceus marker, bounded by [`MAX_MARKER_PAGES`],
/// same-origin Link enforcement, and cycle detection.
///
/// * [`MarkerTarget::Generation`]`(n)` /
///   [`MarkerTarget::NotifyGeneration`]`(n)`: returns the comment
///   carrying exactly `gen=n` under the target's marker (`None` if
///   absent). Searched last-page-first when page 1 advertises a
///   same-origin `rel="last"`, capped at [`MAX_MARKER_PAGES`] with
///   early exit on empty pages.
/// * [`MarkerTarget::Latest`]: returns the sticky-marker comment
///   with the HIGHEST generation tag (untagged = 0; first-seen
///   wins ties), skipping notify-lane comments.
///
/// This is the ownership fallback: `sticky_comment_id` is
/// authoritative; this recovers stale or unpersisted ids.
pub async fn find_sticky_comment_by_marker(
    client: &Client,
    owner: &str,
    repo: &str,
    pr_number: u64,
    target: MarkerTarget,
) -> CaduceusResult<Option<u64>> {
    find_sticky_comment_by_marker_for_identity(
        client,
        owner,
        repo,
        pr_number,
        target,
        &AdoptionIdentity::AnyAuthor,
    )
    .await
}

/// Identity-filtered twin of [`find_sticky_comment_by_marker`]
/// (S3.4a): comments whose author does not satisfy `identity`
/// are invisible to adoption (under `BotOnly`, a PAT-authored
/// marker comment reads as absent — the create path's proof
/// then supersedes with a fresh bot sticky). The unfiltered
/// wrapper above preserves the pre-switch contract for
/// existing callers/tests.
pub async fn find_sticky_comment_by_marker_for_identity(
    client: &Client,
    owner: &str,
    repo: &str,
    pr_number: u64,
    target: MarkerTarget,
    identity: &AdoptionIdentity,
) -> CaduceusResult<Option<u64>> {
    // Fallback identity for pagination (CAD-152): numeric
    // `/repositories/{id}/…` Link URLs name no owner/repo.
    let hint = crate::review::RepositoryId::pagination_hint(owner, repo);
    let path =
        format!("/repos/{owner}/{repo}/issues/{pr_number}/comments?per_page={COMMENTS_PER_PAGE}");
    let first_url = join_api_path(client, &path);
    let first = fetch_marker_page(client, &first_url, hint.as_ref(), 1).await?;
    match target {
        MarkerTarget::Latest => {
            let mut visited = HashSet::new();
            visited.insert(first_url.as_str().to_string());
            let mut best: Option<(u64, u64)> = None; // (generation, id)
            let mut page = 0u32;
            let mut current = Some(first);
            while let Some((wire, response)) = current.take() {
                page += 1;
                for comment in &wire {
                    let body = comment.body.as_deref().unwrap_or_default();
                    if !body.contains(REVIEW_MARKER_PREFIX) || body.contains(NOTIFY_MARKER_PREFIX) {
                        continue;
                    }
                    if !identity.allows_author(comment.user.as_ref().map(|u| u.login.as_str())) {
                        continue;
                    }
                    let generation = marker_generation(body);
                    if best
                        .map(|(best_gen, _)| generation > best_gen)
                        .unwrap_or(true)
                    {
                        best = Some((generation, comment.id));
                    }
                }
                if page >= MAX_MARKER_PAGES {
                    tracing::warn!(
                        cap = MAX_MARKER_PAGES,
                        "sticky marker Latest scan hit page ceiling"
                    );
                    break;
                }
                let next = next_page_url(client, &response, page + 1);
                current = match next {
                    Some(url) if visited.insert(url.as_str().to_string()) => {
                        let fetched =
                            fetch_marker_page(client, &url, hint.as_ref(), page + 1).await?;
                        Some(fetched)
                    }
                    Some(url) => {
                        tracing::warn!(
                            url = %url,
                            "sticky marker Latest scan stopped on cyclic rel=\"next\" link"
                        );
                        None
                    }
                    None => None,
                };
            }
            Ok(best.map(|(_, id)| id))
        }
        MarkerTarget::Generation(n) => {
            find_exact_marker_from_last_page(
                client,
                owner,
                repo,
                pr_number,
                hint.as_ref(),
                &marker_for_generation(n),
                &first_url,
                first,
                identity,
            )
            .await
        }
        MarkerTarget::NotifyGeneration(n) => {
            find_exact_marker_from_last_page(
                client,
                owner,
                repo,
                pr_number,
                hint.as_ref(),
                &notify_marker_for_generation(n),
                &first_url,
                first,
                identity,
            )
            .await
        }
    }
}

/// Fetch and decode one comments page for the marker scan.
async fn fetch_marker_page(
    client: &Client,
    url: &Url,
    hint: Option<&crate::review::RepositoryId>,
    page: u32,
) -> CaduceusResult<(Vec<MarkerCommentWire>, Response)> {
    let response = client
        .get_url_with_identity(url, ACCEPT_VALUE, hint)
        .await?;
    let wire: Vec<MarkerCommentWire> = serde_json::from_slice(&response.body).map_err(|err| {
        CaduceusError::Other(format!(
            "sticky marker search page {page} JSON parse: {err}"
        ))
    })?;
    Ok((wire, response))
}

/// Exact-marker search, last-page-first. `first` is the already
/// fetched page 1 (its same-origin `rel="last"` Link, when
/// present, names the final page capped at [`MAX_MARKER_PAGES`]).
/// Walks pages `last..=2` with early exit on empty pages, or
/// falls back to following a bounded, cycle-checked `rel="next"`
/// chain from page 1 when no `rel="last"` was advertised.
#[allow(clippy::too_many_arguments)] // fixed scan surface
async fn find_exact_marker_from_last_page(
    client: &Client,
    owner: &str,
    repo: &str,
    pr_number: u64,
    hint: Option<&crate::review::RepositoryId>,
    exact_marker: &str,
    first_url: &Url,
    first: (Vec<MarkerCommentWire>, Response),
    identity: &AdoptionIdentity,
) -> CaduceusResult<Option<u64>> {
    let (wire, response) = &first;
    if let Some(id) = find_exact_in_page(wire, exact_marker, identity) {
        return Ok(Some(id));
    }
    let mut visited = HashSet::new();
    visited.insert(first_url.as_str().to_string());
    if let Some(last) = last_page_number(client, response) {
        for page in (2..=last).rev() {
            let url = join_api_path(
                client,
                &format!(
                    "/repos/{owner}/{repo}/issues/{pr_number}/comments\
                     ?per_page={COMMENTS_PER_PAGE}&page={page}"
                ),
            );
            if !visited.insert(url.as_str().to_string()) {
                break;
            }
            let (page_wire, _) = fetch_marker_page(client, &url, hint, page).await?;
            if page_wire.is_empty() {
                break;
            }
            if let Some(id) = find_exact_in_page(&page_wire, exact_marker, identity) {
                return Ok(Some(id));
            }
        }
        return Ok(None);
    }
    // No usable rel="last": follow a bounded, cycle-checked next
    // chain from page 1.
    let mut page = 1u32;
    let mut url = next_page_url(client, response, page + 1);
    while let Some(current) = url.take() {
        if page >= MAX_MARKER_PAGES {
            tracing::warn!(
                cap = MAX_MARKER_PAGES,
                "sticky marker exact-generation scan hit page ceiling"
            );
            break;
        }
        if !visited.insert(current.as_str().to_string()) {
            tracing::warn!(
                url = %current,
                "sticky marker exact-generation scan stopped on cyclic rel=\"next\" link"
            );
            break;
        }
        page += 1;
        let (page_wire, page_response) = fetch_marker_page(client, &current, hint, page).await?;
        if page_wire.is_empty() {
            break;
        }
        if let Some(id) = find_exact_in_page(&page_wire, exact_marker, identity) {
            return Ok(Some(id));
        }
        url = next_page_url(client, &page_response, page + 1);
    }
    Ok(None)
}

fn find_exact_in_page(
    wire: &[MarkerCommentWire],
    exact_marker: &str,
    identity: &AdoptionIdentity,
) -> Option<u64> {
    wire.iter()
        .find(|comment| {
            comment
                .body
                .as_deref()
                .is_some_and(|body| body.contains(exact_marker))
                && identity.allows_author(comment.user.as_ref().map(|u| u.login.as_str()))
        })
        .map(|comment| comment.id)
}

fn same_origin(base: &Url, candidate: &Url) -> bool {
    base.scheme() == candidate.scheme()
        && base.host_str() == candidate.host_str()
        && base.port_or_known_default() == candidate.port_or_known_default()
}

/// The final page number from a response's same-origin
/// `rel="last"` Link, capped at [`MAX_MARKER_PAGES`] (or `None`
/// when absent, cross-origin, or unparseable).
fn last_page_number(client: &Client, response: &Response) -> Option<u32> {
    use reqwest::header::LINK;
    let header = response.headers.get(LINK)?.to_str().ok()?;
    let last_url = last_url_from_link_header(header)?;
    let parsed = Url::parse(&last_url).ok()?;
    if !same_origin(client.base_url(), &parsed) {
        tracing::warn!(
            last_url = %parsed,
            "sticky marker scan ignored cross-origin rel=\"last\" link"
        );
        return None;
    }
    let raw_last = parsed
        .query_pairs()
        .find(|(key, _)| key == "page")
        .and_then(|(_, value)| value.parse::<u32>().ok())?;
    if raw_last > MAX_MARKER_PAGES {
        tracing::warn!(
            raw_last,
            cap = MAX_MARKER_PAGES,
            "sticky marker scan capped rel=\"last\" page number"
        );
    }
    Some(raw_last.min(MAX_MARKER_PAGES))
}

/// Join an API path (with optional query) onto the client's base URL.
fn join_api_path(client: &Client, path: &str) -> Url {
    let (path_only, query) = path.split_once('?').unwrap_or((path, ""));
    let mut url = client.base_url().clone();
    url.set_path(path_only);
    if !query.is_empty() {
        url.set_query(Some(query));
    }
    url
}

/// Parse the `Link: rel="next"` header and build the same-origin
/// next page URL, synthesizing `page=N&per_page=…` when the
/// header omits a query (mirrors `fetch_comments` so test
/// fixtures stay simple). Cross-origin targets return `None`.
fn next_page_url(client: &Client, response: &Response, next_page_number: u32) -> Option<Url> {
    use reqwest::header::LINK;
    let header = response.headers.get(LINK)?.to_str().ok()?;
    let next_url = next_url_from_link_header(header)?;
    let parsed = if next_url.contains("page=") {
        Url::parse(&next_url).ok()?
    } else {
        let (path, query) = next_url.split_once('?').unwrap_or((&next_url, ""));
        let extra = format!("page={next_page_number}&per_page={COMMENTS_PER_PAGE}");
        let combined = if query.is_empty() {
            format!("{path}?{extra}")
        } else {
            format!("{path}?{query}&{extra}")
        };
        Url::parse(&combined).ok()?
    };
    if !same_origin(client.base_url(), &parsed) {
        tracing::warn!(
            next_url = %parsed,
            "sticky marker scan ignored cross-origin rel=\"next\" link"
        );
        return None;
    }
    Some(parsed)
}
