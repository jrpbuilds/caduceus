//! Sticky-marker identity and the uncapped marker-search scan:
//! exact-generation targets search last-page-first and `Latest`
//! walks the full Link chain (the page const bounds only the
//! rerun listener's own scan).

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
/// own budget guard). The sticky marker search no longer caps:
/// exact-generation targets search last-page-first and `Latest`
/// scans the full Link chain, so a long-lived PR's comment
/// count can no longer wedge publication (previously a hard
/// error past 20 pages).
pub const STICKY_MARKER_SEARCH_MAX_PAGES: usize = 20;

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

/// Publishing-identity filter for sticky adoption (S3.4a, bot
/// hygiene): under App identity only the bot's own comments are
/// adoptable — operator PAT stickies are orphaned by design
/// (never adopted, edited, or deleted) and the first bot
/// publication supersedes via create-new. Under static/PAT
/// identity the filter is `AnyAuthor` (pre-switch behaviour
/// unchanged).
///
/// Post-flip slice: the derivation is correct only when the
/// actual publisher is the App bot, which the §2.5 engine flip
/// establishes. Landing pre-flip would compare App-derived
/// identity against PAT-authored stickies and orphan every
/// sticky — land only after the flip per the Phase 3 freeze
/// rule (publish paths untouched during the cutover window).
///
/// S3.4b note: rerun-trust exclusion needs no derivation — it
/// excludes by payload account type (`sender.type == Bot`, a
/// superset of this bot), so this derivation stays S3.4a-local
/// (adoption filtering only).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AdoptionIdentity {
    /// Static/PAT/no-auth publisher: adopt by marker only.
    AnyAuthor,
    /// App publisher: adopt only this login's comments.
    BotOnly(String),
}

impl AdoptionIdentity {
    /// Whether a comment authored by `login` may be adopted.
    /// A missing author (wire shapes without `user`) is
    /// adoptable only under `AnyAuthor` — under `BotOnly`,
    /// unprovable authorship fails closed to create-new.
    pub fn allows_author(&self, login: Option<&str>) -> bool {
        match self {
            AdoptionIdentity::AnyAuthor => true,
            AdoptionIdentity::BotOnly(bot) => login == Some(bot.as_str()),
        }
    }
}

/// Resolve the adoption identity for `client` (S3.4a identity
/// source: the active App credentials via
/// [`Client::bot_login`], never comment text).
pub async fn resolve_adoption_identity(client: &Client) -> CaduceusResult<AdoptionIdentity> {
    Ok(match client.bot_login().await? {
        Some(login) => AdoptionIdentity::BotOnly(login),
        None => AdoptionIdentity::AnyAuthor,
    })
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
/// list for the caduceus marker. No page cap: the scan always
/// terminates at the end of the Link chain, so a long-lived PR
/// (tens of thousands of comments) cannot wedge publication the
/// way the former 20-page hard error did.
///
/// * [`MarkerTarget::Generation`]`(n)` /
///   [`MarkerTarget::NotifyGeneration`]`(n)`: returns the comment
///   carrying exactly `gen=n` under the target's marker (`None` if
///   absent). Searched last-page-first when the first response
///   advertises `rel="last"` — the newest generation is
///   chronologically last, so the common case costs two requests
///   at any thread length; an absent target still scans every
///   page before returning `None` (the create path's proof).
/// * [`MarkerTarget::Latest`]: returns the sticky-marker comment
///   with the HIGHEST generation tag (untagged = 0; first-seen
///   wins ties) — update mode's "the sticky comment is the latest
///   generation" rule. Scans every page (the max may be on any
///   page; a PATCHed-in-place sticky keeps its creation-time
///   position). Notify-lane comments are skipped.
///
/// This is the ownership fallback: `sticky_comment_id` is
/// authoritative; this is the recovery path when the id is stale
/// (gone-state A) or when a crash happened between create and
/// id-persist (crash-heal, AC3).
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
            let mut best: Option<(u64, u64)> = None; // (generation, id)
            let mut page = 0u32;
            let mut current = Some((first_url, first));
            while let Some((_, (wire, response))) = current.take() {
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
                let next = next_page_url(&response, page + 1);
                current = match next {
                    Some(url) => {
                        let fetched =
                            fetch_marker_page(client, &url, hint.as_ref(), page + 1).await?;
                        Some((url, fetched))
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
/// fetched page 1 (its `rel="last"` Link, when present, names the
/// final page). Walks pages last→2, then falls back to following
/// `rel="next"` from page 1 when no `rel="last"` was advertised.
/// Returns the first matching comment id in scan order, or `None`
/// after every page was scanned (the create path's absence proof).
#[allow(clippy::too_many_arguments)] // fixed scan surface
async fn find_exact_marker_from_last_page(
    client: &Client,
    owner: &str,
    repo: &str,
    pr_number: u64,
    hint: Option<&crate::review::RepositoryId>,
    exact_marker: &str,
    first: (Vec<MarkerCommentWire>, Response),
    identity: &AdoptionIdentity,
) -> CaduceusResult<Option<u64>> {
    let (wire, response) = &first;
    if let Some(id) = find_exact_in_page(wire, exact_marker, identity) {
        return Ok(Some(id));
    }
    if let Some(last) = last_page_number(response) {
        for page in (2..=last).rev() {
            let url = join_api_path(
                client,
                &format!(
                    "/repos/{owner}/{repo}/issues/{pr_number}/comments\
                     ?per_page={COMMENTS_PER_PAGE}&page={page}"
                ),
            );
            let (page_wire, _) = fetch_marker_page(client, &url, hint, page).await?;
            if let Some(id) = find_exact_in_page(&page_wire, exact_marker, identity) {
                return Ok(Some(id));
            }
        }
        return Ok(None);
    }
    // No rel="last" (single-page thread, or a fixture that omits
    // it): follow the next chain from page 1 to its end.
    let mut page = 1u32;
    let mut url = next_page_url(response, page + 1);
    while let Some(current) = url.take() {
        page += 1;
        let (page_wire, page_response) = fetch_marker_page(client, &current, hint, page).await?;
        if let Some(id) = find_exact_in_page(&page_wire, exact_marker, identity) {
            return Ok(Some(id));
        }
        url = next_page_url(&page_response, page + 1);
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

/// The final page number from a response's `rel="last"` Link (or
/// `None` when absent/unparseable).
fn last_page_number(response: &Response) -> Option<u32> {
    use reqwest::header::LINK;
    let header = response.headers.get(LINK)?.to_str().ok()?;
    let last_url = last_url_from_link_header(header)?;
    let parsed = Url::parse(&last_url).ok()?;
    parsed
        .query_pairs()
        .find(|(key, _)| key == "page")
        .and_then(|(_, value)| value.parse::<u32>().ok())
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

/// Parse the `Link: rel="next"` header and build the next page URL,
/// synthesizing `page=N&per_page=…` when the header omits a query
/// (mirrors `fetch_comments` so test fixtures stay simple).
fn next_page_url(response: &Response, next_page_number: u32) -> Option<Url> {
    use reqwest::header::LINK;
    let header = response.headers.get(LINK)?.to_str().ok()?;
    let next_url = next_url_from_link_header(header)?;
    if next_url.contains("page=") {
        return Url::parse(&next_url).ok();
    }
    let (path, query) = next_url.split_once('?').unwrap_or((&next_url, ""));
    let extra = format!("page={next_page_number}&per_page={COMMENTS_PER_PAGE}");
    let combined = if query.is_empty() {
        format!("{path}?{extra}")
    } else {
        format!("{path}?{query}&{extra}")
    };
    Url::parse(&combined).ok()
}
