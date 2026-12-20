//! In-tick trusted-comment re-review listener.
//!
//! Step 5.55 of the tick pipeline: for each watched repo's open PRs,
//! scan the PR's issue comments for the configured `rerun_command`
//! (default `/caduceus review`). A comment whose normalized line equals
//! the command, authored by someone on `Config.feedback_author_allowlist`,
//! enqueues an explicit re-review of the CURRENT head SHA through
//! `ReviewStore::enqueue_review_with_reason(..., ExplicitUserRequest)` —
//! deliberately bypassing the auto-discovery dedup so the SAME SHA can
//! be re-reviewed on demand (AC1/AC3).
//!
//! An untrusted author's trigger comment is ignored WITH a structured
//! `review_rerun_skipped_untrusted` event (AC2). Auto-discovery polling
//! NEVER triggers same-SHA re-review: it always enqueues with
//! `AutoDiscovery` and always hits the dedup (AC2).
//!
//! S3.4b rerun-trust exclusion: a bot-authored trigger comment
//! (GitHub `user.type == "Bot"`) NEVER counts as an operator rerun
//! trigger — checked before the allowlist, so even an allowlisted
//! bot login cannot fire (the publishing bot's own sticky text
//! must never self-trigger a re-review). Ignored WITH a structured
//! `review_rerun_skipped_bot` event. Bot identity here is the
//! payload account type — every bot, not only our own App bot
//! (a superset of the App identity S3.4a derives from credentials
//! for sticky adoption; this listener needs no credential
//! derivation and is flip-independent).
//!
//! This module is also the integration seam for future GitHub App
//! re-run controls: an App webhook handler calls
//! `enqueue_review_with_reason(..., ExplicitUserRequest)` directly,
//! bypassing the comment-scan listener entirely.
//!
//! Exactly-once trigger semantics (review feedback): a trigger
//! comment fires at most once, across ticks AND restarts. The
//! consumed-trigger watermark compares each trigger comment's
//! `created_at` against the review queue entry's `queued_at`: an
//! entry queued AFTER a comment proves that comment already fired, so
//! the listener skips it (`skipped_no_trigger`). A comment posted
//! after the entry is fresh and fires. Converges to one run per
//! trigger comment; a NEW comment on the same PR fires a new run.
//!
//! A fresh trigger whose review is already `InProgress` is skipped
//! with `review_rerun_skipped_in_progress`: the explicit path never
//! replaces an in-flight entry (that would orphan the digest-keyed
//! claim file and permanently wedge the re-review — the
//! `enqueue_review_with_reason` InProgress guard). The trigger
//! re-fires on a later tick once the active run completes.
//!
//! Isolation tiers (mirrors): per-PR errors (comment-list
//! HTTP, current-PR fetch, git fetch/merge-base, trust check, matcher)
//! log + count + continue to the next PR; step-level errors (rate
//! limit while listing comments, review-store read/write errors)
//! return `Err` so the tick folds them into `last_error`.

use std::collections::{BTreeMap, HashSet};
use std::sync::Mutex;

use chrono::{DateTime, Utc};
use serde::Deserialize;
use tracing::{info, warn};
use url::Url;

use crate::daemon::orchestration::{Clock, SystemClock};
use crate::daemon::tick::pr_surface::{self, PrListCache, RepoList};
use crate::daemon::tick::review_discovery::prepare_review_target;
use crate::github::issue::COMMENTS_PER_PAGE;
use crate::github::link_header::next_url_from_link_header;
use crate::github::pr::{fetch_pull_request, PullRequestDetail};
use crate::github::{Client, Response, ACCEPT_VALUE};
use crate::infra::config::Config;
use crate::infra::error::{CaduceusError, CaduceusResult};
use crate::repo::BareMirror;
use crate::review::sticky_comment::STICKY_MARKER_SEARCH_MAX_PAGES;
use crate::review::RepositoryId;
use crate::scheduler::circuit::CircuitStore;
use crate::state::review::{EnqueueReason, ReviewEnqueueOutcome, ReviewQueueState, ReviewStore};
use crate::worktree::git_runner::GitRunner;

// Event constants + emission shape

/// Rerun event: a trusted-author trigger comment matched and
/// the explicit re-review enqueue was attempted.
pub const RERUN_REQUESTED_EVENT: &str = "review_rerun_requested";
/// Rerun event: a trigger comment from an author NOT on the
/// `feedback_author_allowlist` was ignored (AC2).
pub const RERUN_SKIPPED_UNTRUSTED_EVENT: &str = "review_rerun_skipped_untrusted";
/// Rerun event: a bot-authored trigger comment was ignored
/// (S3.4b — bot comments never count as operator rerun triggers,
/// even when the bot login is on the feedback allowlist).
pub const RERUN_SKIPPED_BOT_EVENT: &str = "review_rerun_skipped_bot";
/// Rerun event: a fresh trusted trigger was skipped because
/// the review for that `(repo, pr, head_sha)` is already `InProgress`
/// — the explicit path never replaces an in-flight entry (the
/// orphaned-claim wedge fix); the trigger fires once the run completes.
pub const RERUN_SKIPPED_IN_PROGRESS_EVENT: &str = "review_rerun_skipped_in_progress";

/// Emit `review_rerun_requested` (trusted trigger → enqueue attempted).
fn emit_rerun_requested(repo: &str, pr: u64, author: &str, head_sha: &str) {
    info!(
        target: "caduceus",
        event = RERUN_REQUESTED_EVENT,
        repo = repo,
        pr = pr,
        author = author,
        head_sha = head_sha,
        "trusted comment requested an explicit re-review"
    );
}

/// Emit `review_rerun_skipped_untrusted` (trigger ignored, AC2).
fn emit_rerun_skipped_untrusted(repo: &str, pr: u64, author: &str, head_sha: &str) {
    info!(
        target: "caduceus",
        event = RERUN_SKIPPED_UNTRUSTED_EVENT,
        repo = repo,
        pr = pr,
        author = author,
        head_sha = head_sha,
        "rerun trigger ignored: author not on the feedback allowlist"
    );
}

/// Emit `review_rerun_skipped_bot` (trigger ignored, S3.4b:
/// bot-authored comments never count as operator rerun triggers).
fn emit_rerun_skipped_bot(repo: &str, pr: u64, author: &str, head_sha: &str) {
    info!(
        target: "caduceus",
        event = RERUN_SKIPPED_BOT_EVENT,
        repo = repo,
        pr = pr,
        author = author,
        head_sha = head_sha,
        "rerun trigger ignored: bot-authored comments never count as operator triggers"
    );
}

/// Emit `review_rerun_skipped_in_progress` (fresh trusted trigger,
/// review already running — benign skip, re-fires after completion).
fn emit_rerun_skipped_in_progress(repo: &str, pr: u64, author: &str, head_sha: &str) {
    info!(
        target: "caduceus",
        event = RERUN_SKIPPED_IN_PROGRESS_EVENT,
        repo = repo,
        pr = pr,
        author = author,
        head_sha = head_sha,
        "rerun trigger skipped: review already in progress"
    );
}

// Pure matcher + trust check (Task 2, — no I/O, no logging)

/// Normalize one text line: trim surrounding whitespace, collapse
/// internal runs of whitespace to a single space, and fold case.
/// `split_whitespace` already drops leading/trailing/empty runs, so
/// the join is exactly "trim + collapse".
fn normalize_line(line: &str) -> String {
    line.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

/// True when `body` contains a line that, after whitespace
/// normalization + case folding, equals `command`.
///
/// Exact-line match ONLY (decision): `/caduceus review please`
/// does NOT match — the line must equal the command after
/// normalization. This prevents matching inside a longer sentence
/// (no substring classification).
///
/// Lines inside fenced code blocks (``` or ~~~, toggled the way
/// GitHub's renderer toggles them) are SKIPPED: an allowlisted author
/// quoting the command in a code sample must not false-trigger
/// (review feedback — the fence is a spoof vector even though the
/// trust gate blocks untrusted abuse).
pub fn comment_matches_rerun_command(body: &str, command: &str) -> bool {
    let needle = normalize_line(command);
    if needle.is_empty() {
        return false;
    }
    let mut in_fence = false;
    for line in body.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            continue;
        }
        if normalize_line(line) == needle {
            return true;
        }
    }
    false
}

/// True when `author` is on the allowlist. Fail-closed: an EMPTY
/// allowlist trusts nobody. Mirrors `partition_comments`' filter
/// (`src/github/issue.rs`) so the two trust checks cannot diverge.
pub fn is_trusted_author(author: &str, allowlist: &[String]) -> bool {
    !allowlist.is_empty() && allowlist.iter().any(|a| a == author)
}

/// True when the comment was authored by a bot account (GitHub
/// `user.type == "Bot"`, decoded at list time). S3.4b: bot-authored
/// comments never count as operator rerun triggers. The check is
/// deliberately account-type-based, never login-shape- or
/// comment-text-based, and covers every bot — a superset of the
/// publishing App's own bot identity.
pub(crate) fn is_bot_authored(comment: &PrComment) -> bool {
    comment.author_is_bot
}

// ---------------------------------------------------------------------------
// Stats + budget (Task 4 fills the step function)
// ---------------------------------------------------------------------------

/// Per-tick cap on explicit re-review admissions. Explicit requests do
/// NOT consume `max_reviews_per_tick` (the auto-discovery budget);
/// this small constant prevents a flood of trigger comments from
/// overwhelming the worker pool. Hard-coded constant, not a config knob
/// (defer the knob until POC evidence).
pub const RERUN_PER_TICK_BUDGET: usize = 8;

/// Tick-wide rerun listener counters (mirrors `ReviewDiscoveryStats`).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ReviewRerunStats {
    pub repos_scanned: u32,
    pub prs_scanned: u32,
    pub trigger_matched: u32,
    pub enqueued: u32,
    pub skipped_untrusted: u32,
    /// Bot-authored triggers ignored (S3.4b rerun-trust exclusion).
    pub skipped_bot: u32,
    pub skipped_in_progress: u32,
    pub skipped_no_trigger: u32,
    pub failed_prs: u32,
    pub failed_repos: u32,
    /// Watched repos skipped because the `repository_pr_surface`
    /// circuit is open (#455). Sibling of
    /// [`crate::daemon::tick::review_discovery::ReviewDiscoveryStats::repos_circuit_open`].
    pub repos_circuit_open: u32,
    pub budget_exhausted: bool,
}

// Public test seams (pattern)

/// Public test seam: the structured `review_rerun_requested`
/// emitter, for event-capture tests.
pub fn emit_rerun_requested_for_tests(repo: &str, pr: u64, author: &str, head_sha: &str) {
    emit_rerun_requested(repo, pr, author, head_sha)
}

/// Public test seam: the structured
/// `review_rerun_skipped_untrusted` emitter, for event-capture tests.
pub fn emit_rerun_skipped_untrusted_for_tests(repo: &str, pr: u64, author: &str, head_sha: &str) {
    emit_rerun_skipped_untrusted(repo, pr, author, head_sha)
}

/// Public test seam: the structured
/// `review_rerun_skipped_bot` emitter, for event-capture tests.
pub fn emit_rerun_skipped_bot_for_tests(repo: &str, pr: u64, author: &str, head_sha: &str) {
    emit_rerun_skipped_bot(repo, pr, author, head_sha)
}

/// Public test seam: the structured
/// `review_rerun_skipped_in_progress` emitter, for event-capture tests.
pub fn emit_rerun_skipped_in_progress_for_tests(repo: &str, pr: u64, author: &str, head_sha: &str) {
    emit_rerun_skipped_in_progress(repo, pr, author, head_sha)
}

// Comment listing (bounded pagination)

/// One comment row from `/issues/{n}/comments` — only the fields the
/// rerun listener needs. Deliberately NOT `MarkerCommentWire`
/// (sticky_comment.rs) which lacks `user.login`. `created_at` feeds
/// the consumed-trigger watermark (review feedback): a comment
/// older than the queue entry's `queued_at` already fired.
#[derive(Debug, Deserialize)]
pub(crate) struct PrCommentWire {
    pub user: Option<PrCommentUserWire>,
    pub body: Option<String>,
    pub created_at: Option<DateTime<Utc>>,
}

/// The `user` object inside a comment row; `login` is `None` for
/// deleted accounts where GitHub omits/nullifies `user`.
/// `account_type` is the payload's `type` discriminator ("User" /
/// "Bot") — the S3.4b bot-authorship signal. Absent on fixtures
/// and older payloads; absent ⇒ not a bot (the allowlist still
/// gates authorship).
#[derive(Debug, Deserialize)]
pub(crate) struct PrCommentUserWire {
    pub login: Option<String>,
    #[serde(default, rename = "type")]
    pub account_type: Option<String>,
}

/// One decoded PR comment: author login, body, and creation time.
#[derive(Debug, Clone)]
pub(crate) struct PrComment {
    pub author: String,
    /// True when the payload's `user.type` is `"Bot"` (S3.4b).
    pub author_is_bot: bool,
    pub body: String,
    pub created_at: Option<DateTime<Utc>>,
}

/// List a PR's issue comments (the same endpoint the sticky-marker
/// search uses), capped at [`STICKY_MARKER_SEARCH_MAX_PAGES`] pages.
/// Errors propagate to the per-PR tier of the listener.
pub(crate) async fn list_pr_comments(
    client: &Client,
    owner: &str,
    repo: &str,
    pr_number: u64,
) -> CaduceusResult<Vec<PrComment>> {
    // Fallback identity for pagination (CAD-152): numeric
    // `/repositories/{id}/…` Link URLs name no owner/repo.
    let hint = crate::review::RepositoryId::pagination_hint(owner, repo);
    let path =
        format!("/repos/{owner}/{repo}/issues/{pr_number}/comments?per_page={COMMENTS_PER_PAGE}");
    let mut page = 0usize;
    let mut url: Option<Url> = Some(join_api_path(client, &path));
    let mut all = Vec::new();
    while let Some(current) = url.take() {
        if page >= STICKY_MARKER_SEARCH_MAX_PAGES {
            return Err(CaduceusError::Other(format!(
                "rerun comment scan exceeded {STICKY_MARKER_SEARCH_MAX_PAGES} pages \
                 for {owner}/{repo}#{pr_number}"
            )));
        }
        page += 1;
        let response = client
            .get_url_with_identity(&current, ACCEPT_VALUE, hint.as_ref())
            .await?;
        let wire: Vec<PrCommentWire> = serde_json::from_slice(&response.body).map_err(|err| {
            CaduceusError::Other(format!("rerun comment scan page {page} JSON parse: {err}"))
        })?;
        for comment in wire {
            let user = comment.user;
            let author_is_bot =
                user.as_ref().and_then(|u| u.account_type.as_deref()) == Some("Bot");
            all.push(PrComment {
                author: user.and_then(|u| u.login).unwrap_or_default(),
                author_is_bot,
                body: comment.body.unwrap_or_default(),
                created_at: comment.created_at,
            });
        }
        url = next_page_url(&response, page as u32 + 1);
    }
    Ok(all)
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
/// (mirrors `sticky_comment.rs`'s `next_page_url` so test fixtures
/// stay simple).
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

/// The row's advertised head SHA, or `""` when the wire row is
/// missing it (used for event fields on the untrusted-author path,
/// which does not fetch the current PR).
fn row_head_sha(row: &PullRequestDetail) -> &str {
    row.head
        .as_ref()
        .and_then(|h| h.sha.as_deref())
        .unwrap_or("")
}

/// Consumed-trigger watermark (review feedback): true when the
/// review queue already holds an entry for `(repo, pr)` whose
/// `queued_at` is LATER than the comment's `created_at`. An entry
/// queued after a comment proves that comment already fired on an
/// earlier tick — re-firing it would re-enqueue the same re-review
/// forever (the every-tick re-admission loop). A comment whose
/// `created_at` is unknown (`None`, e.g. a fixture or an API that
/// omits the field) is NEVER assumed consumed — it may fire.
fn trigger_already_consumed(
    snapshot: &ReviewQueueState,
    repo: &str,
    pr: u64,
    comment_created_at: Option<DateTime<Utc>>,
) -> bool {
    match comment_created_at {
        None => false,
        Some(created_at) => snapshot.entries.values().any(|e| {
            e.target.repository.full_name() == repo
                && e.target.pull_request == pr
                && e.queued_at > created_at
        }),
    }
}

// The listener step (Task 4, isolation tiers)

/// Step 5.55 of the tick: trusted-comment re-review listener.
///
/// For each watched repo's open PRs (re-listed here — step 5.5 does
/// not expose its list), scan the PR's issue comments for the
/// configured `rerun_command`. A matching line from an allowlisted
/// author enqueues an explicit re-review of the CURRENT head SHA
/// (fetched via the single-PR endpoint at trigger time, — the
/// head may have moved since the comment was posted; the explicit
/// review is for the head at enqueue time, AC1). Untrusted authors
/// are ignored with `review_rerun_skipped_untrusted` (AC2).
///
/// Exactly-once per trigger comment: a comment whose `created_at`
/// predates the queue entry's `queued_at` already fired and is
/// skipped (`skipped_no_trigger`); matching comments are scanned
/// NEWEST-first so a consumed older trigger cannot shadow a fresh
/// one. A fresh trusted trigger whose review is already `InProgress`
/// is skipped with `review_rerun_skipped_in_progress` (the explicit
/// path never replaces an in-flight entry) and re-fires after the
/// active run completes.
///
/// Explicit requests do NOT consume `max_reviews_per_tick` (the
/// auto-discovery budget); they are capped at
/// [`RERUN_PER_TICK_BUDGET`] per tick.
///
/// Returns `Err` ONLY for step-level failures (rate limit while
/// listing comments or pulls; review-store read/write errors).
/// Everything per-repo / per-PR is logged + counted (isolation
/// tiers).
///
/// `circuit` / `cache` mirror the discovery step so a PRs-disabled
/// repo is skipped once per tick across both passes (#455).
#[allow(clippy::too_many_arguments)] // rerun + PR-surface circuit (#455)
pub(crate) async fn poll_rerun_step(
    repos: &[String],
    client: &Client,
    cfg: &Config,
    review_store: &ReviewStore,
    runner: &GitRunner,
    resolve_remote: &dyn Fn(&str, &str) -> CaduceusResult<String>,
    circuit: Option<&Mutex<CircuitStore>>,
    clock: &dyn Clock,
    cache: &mut PrListCache,
) -> CaduceusResult<ReviewRerunStats> {
    let ar = match cfg.auto_review() {
        Some(ar) => ar,
        // Whole step gated on `auto_review.enabled` — trusted-comment
        // re-review is meaningless without the review engine running.
        None => return Ok(ReviewRerunStats::default()),
    };
    if !ar.enabled {
        return Ok(ReviewRerunStats::default());
    }

    // One queue snapshot per tick, shared by every PR's
    // consumed-trigger watermark check. A store read failure is a
    // step-level condition: the whole step folds it into
    // `last_error` rather than silently skipping every trigger.
    let queue_snapshot = review_store.review_queue_snapshot()?;

    let mut stats = ReviewRerunStats::default();
    // Lazy per-repo mirror cache (pattern, same as discovery).
    let mut mirrors: BTreeMap<String, BareMirror> = BTreeMap::new();
    // Per-tick dedup: one enqueue per `(repo, pr)` per tick.
    // The watermark above is the PERSISTED dedup (across ticks and
    // restarts); this HashSet only prevents two enqueues in the SAME
    // tick when duplicate trigger rows exist.
    let mut enqueued_this_tick: HashSet<(String, u64)> = HashSet::new();

    for repo in repos {
        // Parse the `owner/repo` slug. Malformed slugs cannot happen
        // for validated config / API discovery, but a safety net keeps
        // the loop total.
        let Some((owner, name)) = repo.split_once('/') else {
            warn!(
                target: "caduceus",
                repo = repo,
                "review rerun: malformed repo slug; skipping"
            );
            stats.failed_repos += 1;
            continue;
        };

        let pulls = match pr_surface::list_or_skip(
            repo,
            owner,
            name,
            client,
            circuit,
            clock,
            cache,
            "review rerun",
        )
        .await?
        {
            RepoList::Pulls(pulls) => {
                stats.repos_scanned += 1;
                pulls
            }
            RepoList::SkippedOpen => {
                stats.repos_circuit_open += 1;
                continue;
            }
            RepoList::FailedTransient => {
                stats.failed_repos += 1;
                continue;
            }
        };

        for row in &pulls {
            // Budget check BEFORE any per-PR work so an exhausted
            // budget does no comment scanning (pattern).
            if stats.enqueued >= RERUN_PER_TICK_BUDGET as u32 {
                stats.budget_exhausted = true;
                break;
            }
            let Some(pr_number) = row.number else {
                stats.failed_prs += 1;
                continue;
            };
            stats.prs_scanned += 1;

            // 1. Comment scan (bounded pagination). Per-PR tier:
            //    HTTP errors log + count + continue.
            let comments = match list_pr_comments(client, owner, name, pr_number).await {
                Ok(comments) => comments,
                Err(err @ CaduceusError::RateLimited { .. }) => return Err(err),
                Err(err) => {
                    warn!(
                        target: "caduceus",
                        error = %err,
                        repo = repo,
                        pr = pr_number,
                        "review rerun: comment list failed; skipping PR"
                    );
                    stats.failed_prs += 1;
                    continue;
                }
            };

            // 2. Matching comments (exact-line matcher). Scanned
            //    NEWEST-first so a consumed older trigger cannot
            //    shadow a fresh one (review feedback).
            let matching: Vec<&PrComment> = comments
                .iter()
                .filter(|c| comment_matches_rerun_command(&c.body, &ar.rerun_command))
                .collect();
            if matching.is_empty() {
                stats.skipped_no_trigger += 1;
                continue;
            }
            stats.trigger_matched += 1;

            // 3. Pick the trigger: the newest matching comment that is
            //    BOTH fresh (not already consumed by an earlier
            //    enqueue) AND trusted AND not bot-authored (S3.4b).
            //    Consumed comments are skipped silently — they already
            //    fired. An untrusted FRESH comment is skipped WITH the
            //    untrusted event (AC2) and a bot-authored FRESH comment
            //    WITH the bot event (S3.4b); neither blocks an older
            //    trusted fresh trigger.
            let mut trigger: Option<&PrComment> = None;
            let mut skip_seen = false;
            for comment in matching.iter().rev() {
                if trigger_already_consumed(&queue_snapshot, repo, pr_number, comment.created_at) {
                    // Newest consumed ⇒ every older matching comment is
                    // consumed too (older `created_at` ≤ newest ≤ the
                    // entry's `queued_at`); nothing left to fire.
                    break;
                }
                if is_bot_authored(comment) {
                    // S3.4b: bot-authored comments never count as
                    // operator rerun triggers — checked BEFORE the
                    // allowlist so even an allowlisted bot login
                    // cannot self-trigger. An older trusted fresh
                    // trigger may still fire (same continue shape
                    // as the untrusted arm).
                    emit_rerun_skipped_bot(repo, pr_number, &comment.author, row_head_sha(row));
                    stats.skipped_bot += 1;
                    skip_seen = true;
                    continue;
                }
                if !is_trusted_author(&comment.author, &cfg.feedback_author_allowlist) {
                    emit_rerun_skipped_untrusted(
                        repo,
                        pr_number,
                        &comment.author,
                        row_head_sha(row),
                    );
                    stats.skipped_untrusted += 1;
                    skip_seen = true;
                    continue;
                }
                trigger = Some(comment);
                break;
            }
            let Some(trigger) = trigger else {
                if !skip_seen {
                    stats.skipped_no_trigger += 1;
                }
                continue;
            };

            // 4. Resolve the CURRENT head/base at trigger time (AC1).
            //    A 404 (gone PR) surfaces as `Ok(None)` — log and skip.
            let Some(current) = fetch_pull_request(client, owner, name, pr_number).await? else {
                warn!(
                    target: "caduceus",
                    repo = repo,
                    pr = pr_number,
                    "review rerun: PR gone; skipping"
                );
                stats.failed_prs += 1;
                continue;
            };
            let (Some(head_sha), Some(base_sha), Some(base_ref)) = (
                current.head.as_ref().and_then(|h| h.sha.as_deref()),
                current.base.as_ref().and_then(|b| b.sha.as_deref()),
                current.base.as_ref().and_then(|b| b.ref_name.as_deref()),
            ) else {
                warn!(
                    target: "caduceus",
                    repo = repo,
                    pr = pr_number,
                    "review rerun: current PR row malformed; skipping"
                );
                stats.failed_prs += 1;
                continue;
            };

            // 5. Per-tick `(repo, pr)` dedup.
            if !enqueued_this_tick.insert((repo.to_string(), pr_number)) {
                continue;
            }

            // 6. Lazy mirror bootstrap: only when this repo has a
            //    trusted trigger that reached the enqueue stage.
            let mirror = match mirrors.get(repo) {
                Some(m) => m,
                None => {
                    let remote = match resolve_remote(owner, name) {
                        Ok(remote) => remote,
                        Err(err) => {
                            warn!(
                                target: "caduceus",
                                error = %err,
                                repo = repo,
                                "review rerun: remote resolve failed; skipping repo"
                            );
                            stats.failed_repos += 1;
                            break;
                        }
                    };
                    match BareMirror::ensure(runner, cfg, owner, name, &remote, base_ref).await {
                        Ok(m) => {
                            mirrors.insert(repo.to_string(), m);
                            mirrors.get(repo).expect("just inserted")
                        }
                        Err(err) => {
                            warn!(
                                target: "caduceus",
                                error = %err,
                                repo = repo,
                                "review rerun: mirror ensure failed; skipping repo"
                            );
                            stats.failed_repos += 1;
                            break;
                        }
                    }
                }
            };

            // 7. Prepare the target via the same mirror fetch +
            //    merge-base as auto-discovery (`prepare_review_target`)
            //    so the two admission paths cannot diverge. Git errors
            //    are per-PR: log + count + continue.
            let repository_id = RepositoryId {
                owner: owner.to_string(),
                repo: name.to_string(),
            };
            let target = match prepare_review_target(
                runner,
                mirror,
                &repository_id,
                pr_number,
                head_sha,
                base_sha,
                base_ref,
            )
            .await
            {
                Ok(target) => target,
                Err(err) => {
                    warn!(
                        target: "caduceus",
                        error = %err,
                        repo = repo,
                        pr = pr_number,
                        "review rerun: admission failed; skipping PR"
                    );
                    stats.failed_prs += 1;
                    continue;
                }
            };

            // 8. Explicit enqueue (dedup bypass, AC1/AC3). Store-write
            //    errors are step-level.
            match review_store
                .enqueue_review_with_reason(&target, EnqueueReason::ExplicitUserRequest)
            {
                Ok(ReviewEnqueueOutcome::Inserted) => {
                    emit_rerun_requested(repo, pr_number, &trigger.author, head_sha);
                    stats.enqueued += 1;
                }
                Ok(ReviewEnqueueOutcome::AlreadyPresent) => {
                    // Benign skip (review feedback): the review
                    // for this (repo, pr, head_sha) is already
                    // InProgress and the explicit path never replaces
                    // an in-flight entry (that would orphan the
                    // digest-keyed claim file and permanently wedge
                    // the re-review). The trigger re-fires on a later
                    // tick once the active run completes.
                    emit_rerun_skipped_in_progress(repo, pr_number, &trigger.author, head_sha);
                    stats.skipped_in_progress += 1;
                }
                Err(err) => return Err(err),
            }
        }
    }
    Ok(stats)
}

/// Public test seam: the listener step. Same body as
/// `poll_rerun_step` with the circuit disabled and a fresh cache.
pub async fn poll_rerun_step_for_tests(
    repos: &[String],
    client: &Client,
    cfg: &Config,
    review_store: &ReviewStore,
    runner: &GitRunner,
    resolve_remote: &dyn Fn(&str, &str) -> CaduceusResult<String>,
) -> CaduceusResult<ReviewRerunStats> {
    let clock = SystemClock;
    let mut cache = PrListCache::new();
    poll_rerun_step(
        repos,
        client,
        cfg,
        review_store,
        runner,
        resolve_remote,
        None,
        &clock,
        &mut cache,
    )
    .await
}

/// Extended test seam: injectable PR-surface circuit, clock, and
/// shared list cache (for the list-once and circuit lifecycle tests).
#[allow(clippy::too_many_arguments)] // mirrors poll_rerun_step (#455)
pub async fn poll_rerun_step_for_tests_with_surface(
    repos: &[String],
    client: &Client,
    cfg: &Config,
    review_store: &ReviewStore,
    runner: &GitRunner,
    resolve_remote: &dyn Fn(&str, &str) -> CaduceusResult<String>,
    circuit: Option<&Mutex<CircuitStore>>,
    clock: &dyn Clock,
    cache: &mut PrListCache,
) -> CaduceusResult<ReviewRerunStats> {
    poll_rerun_step(
        repos,
        client,
        cfg,
        review_store,
        runner,
        resolve_remote,
        circuit,
        clock,
        cache,
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::github::HttpCache;
    use crate::infra::config::GitHubAppConfig;
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const MOCK_TOKEN: &str = "ghs_mock_installation_token_value";

    fn test_pem() -> String {
        use rsa::pkcs8::{EncodePrivateKey, LineEnding};
        let mut rng = getrandom::SysRng;
        rsa::PrivateKey::new(&mut rng, 2048)
            .expect("test key generates")
            .to_pkcs8_pem(LineEnding::LF)
            .expect("test key encodes as PEM")
            .to_string()
    }

    #[tokio::test]
    async fn list_pr_comments_page2_numeric_link_carries() {
        // CAD-152: the rerun comment scan paginates via numeric
        // `/repositories/{id}/…` Link URLs; page 2 must carry the
        // installation credential via the threaded hint.
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/repos/Barkway/app/installation"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": 194573525,
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/app/installations/194573525/access_tokens"))
            .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({
                "token": MOCK_TOKEN,
                "expires_at": "2030-01-01T00:00:00Z",
            })))
            .mount(&server)
            .await;
        let comment = |body: &str| {
            serde_json::json!({
                "body": body,
                "user": {"login": "octocat"},
                "created_at": "2026-01-01T00:00:00Z",
            })
        };
        Mock::given(method("GET"))
            .and(path("/repos/Barkway/app/issues/7/comments"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header(
                        "link",
                        format!(
                            "<{}/repositories/1298625952/issues/7/comments?per_page=100&page=2>; rel=\"next\"",
                            server.uri()
                        ),
                    )
                    .set_body_json(serde_json::json!([comment("first")])),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/repositories/1298625952/issues/7/comments"))
            .and(header("authorization", format!("Bearer {MOCK_TOKEN}")))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!([comment("second")])),
            )
            .mount(&server)
            .await;

        let state_dir =
            std::env::temp_dir().join(format!("caduceus-rerun-page2-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&state_dir);
        std::fs::create_dir_all(&state_dir).expect("state dir");
        let mut cfg = Config::test_defaults(&state_dir);
        cfg.api_base = server.uri();
        cfg.github_app = Some(GitHubAppConfig {
            app_id: 1234567,
            private_key_path: None,
            private_key_env: Some("CADUCEUS_GITHUB_APP_PRIVATE_KEY".to_string()),
            installation_id: None,
        });
        let client =
            temp_env::with_var("CADUCEUS_GITHUB_APP_PRIVATE_KEY", Some(test_pem()), || {
                let cache = HttpCache::open(&state_dir).expect("cache opens");
                Client::with_cache(&cfg, cache).expect("client builds")
            });

        let comments = list_pr_comments(&client, "Barkway", "app", 7)
            .await
            .expect("rerun comment scan completes across numeric page 2");
        assert_eq!(comments.len(), 2);
        let requests = server.received_requests().await.expect("recorded requests");
        let page2 = requests
            .iter()
            .find(|r| r.url.path() == "/repositories/1298625952/issues/7/comments")
            .expect("page-2 request recorded");
        assert_eq!(
            page2
                .headers
                .get("authorization")
                .and_then(|v| v.to_str().ok()),
            Some(format!("Bearer {MOCK_TOKEN}").as_str()),
            "page-2 request carries the installation token"
        );
        let _ = std::fs::remove_dir_all(&state_dir);
    }
}
