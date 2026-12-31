//! In-tick trusted-comment re-review listener.
//!
//! For each watched repo's open PRs,
//! scan the PR's issue comments for the configured `rerun_command`
//! (default `/caduceus review`). A comment whose normalized line equals
//! the command, authored by someone on `Config.feedback_author_allowlist`,
//! enqueues an explicit re-review of the CURRENT head SHA through
//! `ReviewStore::enqueue_review_with_reason(..., ExplicitUserRequest)` —
//! deliberately bypassing the auto-discovery dedup so the SAME SHA can
//! be re-reviewed on demand.
//!
//! An untrusted author's trigger comment is ignored WITH a structured
//! `review_rerun_skipped_untrusted` event. Auto-discovery polling
//! NEVER triggers same-SHA re-review: it always enqueues with
//! `AutoDiscovery` and always hits the dedup.
//!
//! Rerun-trust exclusion: a bot-authored trigger comment
//! (GitHub `user.type == "Bot"`) NEVER counts as an operator rerun
//! trigger — checked before the allowlist, so even an allowlisted
//! bot login cannot fire (the publishing bot's own sticky text
//! must never self-trigger a re-review). Ignored WITH a structured
//! `review_rerun_skipped_bot` event. Bot identity here is the
//! payload account type — every bot, not only our own App bot
//! (a superset of the App identity derived from credentials
//! for sticky adoption; this listener needs no credential
//! derivation and is flip-independent).
//!
//! This module is also the integration seam for future GitHub App
//! re-run controls: an App webhook handler calls
//! `enqueue_review_with_reason(..., ExplicitUserRequest)` directly,
//! bypassing the comment-scan listener entirely.
//!
//! Exactly-once trigger semantics: a trigger comment fires at most
//! once, across ticks AND restarts. After a successful explicit
//! enqueue the listener records that comment's `created_at` in
//! `<state_dir>/rerun_consumed.json`. A later discovery enqueue for
//! the same PR does not consume the trigger. A comment posted after
//! the recorded timestamp is fresh and fires.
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

use crate::daemon::orchestration::Clock;
#[cfg(feature = "test-seams")]
use crate::daemon::orchestration::SystemClock;
use crate::daemon::tick::pr_surface::{self, PrListCache, RepoList};
use crate::daemon::tick::review_discovery::{
    cleanup_failed_fork_admission, prepare_fork_review_target, prepare_review_target,
    ForkRemoteResolver,
};
use crate::github::client::http_helpers::join_api_path as join_client_api_path;
use crate::github::fork_gate::classify_fork;
use crate::github::issue::COMMENTS_PER_PAGE;
use crate::github::link_header::{next_url_from_link_header, synthesize_next_page_query};
use crate::github::pr::{fetch_pull_request, PullRequestDetail};
use crate::github::{Client, RateLimitBudgetTier, Response, ACCEPT_VALUE};
use crate::infra::config::Config;
use crate::infra::error::{CaduceusError, CaduceusResult};
use crate::repo::BareMirror;
use crate::review::sticky_comment::STICKY_MARKER_SEARCH_MAX_PAGES;
use crate::review::RepositoryId;
use crate::scheduler::circuit::CircuitStore;
use crate::state::review::{EnqueueReason, ReviewEnqueueOutcome, ReviewStore};
use crate::worktree::git_runner::GitRunner;

// Event constants + emission shape

/// Rerun event: a trusted-author trigger comment matched and
/// the explicit re-review enqueue was attempted.
pub const RERUN_REQUESTED_EVENT: &str = "review_rerun_requested";
/// Rerun event: a trigger comment from an author NOT on the
/// `feedback_author_allowlist` was ignored.
pub const RERUN_SKIPPED_UNTRUSTED_EVENT: &str = "review_rerun_skipped_untrusted";
/// Rerun event: a bot-authored trigger comment was ignored
/// (bot comments never count as operator rerun triggers,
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

/// Emit `review_rerun_skipped_untrusted` (trigger ignored).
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

/// Emit `review_rerun_skipped_bot` (trigger ignored,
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

// Pure matcher + trust check — no I/O, no logging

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
    !allowlist.is_empty() && allowlist.iter().any(|a| a.eq_ignore_ascii_case(author))
}

/// True when the comment was authored by a bot account (GitHub
/// `user.type == "Bot"`, decoded at list time). Bot-authored
/// comments never count as operator rerun triggers. The check is
/// deliberately account-type-based, never login-shape- or
/// comment-text-based, and covers every bot — a superset of the
/// publishing App's own bot identity.
pub(crate) fn is_bot_authored(comment: &PrComment) -> bool {
    comment.author_is_bot
}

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
    /// Bot-authored triggers ignored (rerun-trust exclusion).
    pub skipped_bot: u32,
    pub skipped_in_progress: u32,
    pub skipped_no_trigger: u32,
    pub failed_prs: u32,
    pub failed_repos: u32,
    /// Watched repos skipped because the `repository_pr_surface`
    /// circuit is open. Sibling of
    /// [`crate::daemon::tick::review_discovery::ReviewDiscoveryStats::repos_circuit_open`].
    pub repos_circuit_open: u32,
    pub budget_exhausted: bool,
}

// Comment listing (bounded pagination)

/// One comment row from `/issues/{n}/comments` — only the fields the
/// rerun listener needs. Deliberately NOT `MarkerCommentWire`
/// (sticky_comment.rs) which lacks `user.login`. `created_at` feeds
/// the consumed-trigger watermark: a comment at or before the
/// recorded `rerun_consumed.json` timestamp already fired.
#[derive(Debug, Deserialize)]
pub(crate) struct PrCommentWire {
    pub user: Option<PrCommentUserWire>,
    pub body: Option<String>,
    pub created_at: Option<DateTime<Utc>>,
}

/// The `user` object inside a comment row; `login` is `None` for
/// deleted accounts where GitHub omits/nullifies `user`.
/// `account_type` is the payload's `type` discriminator ("User" /
/// "Bot") — the bot-authorship signal. Absent on fixtures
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
    /// True when the payload's `user.type` is `"Bot"`.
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
    // Fallback identity for pagination: numeric
    // `/repositories/{id}/…` Link URLs name no owner/repo.
    let hint = crate::review::RepositoryId::pagination_hint(owner, repo);
    let path =
        format!("/repos/{owner}/{repo}/issues/{pr_number}/comments?per_page={COMMENTS_PER_PAGE}");
    let mut page = 0usize;
    let mut url: Option<Url> = Some(join_client_api_path(client.base_url(), &path));
    let mut all = Vec::new();
    let mut visited = HashSet::new();
    while let Some(current) = url.take() {
        crate::github::link_header::remember_page_url(
            &mut visited,
            &current,
            &format!("rerun comment scan for {owner}/{repo}#{pr_number}"),
        )?;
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
        url = next_page_url(client, &response, page as u32 + 1)?;
    }
    Ok(all)
}

/// Parse the `Link: rel="next"` header and build the next page URL,
/// synthesizing `page=N&per_page=…` when the header omits a query
/// (mirrors `sticky_comment.rs`'s `next_page_url` so test fixtures
/// stay simple). Cross-origin or unparseable next URLs are errors.
fn next_page_url(
    client: &Client,
    response: &Response,
    next_page_number: u32,
) -> CaduceusResult<Option<Url>> {
    use crate::github::link_header::same_origin_next_url;
    use reqwest::header::LINK;
    let Some(header) = response.headers.get(LINK).and_then(|h| h.to_str().ok()) else {
        return Ok(None);
    };
    let Some(next_url) = next_url_from_link_header(header) else {
        return Ok(None);
    };
    let raw = synthesize_next_page_query(&next_url, next_page_number, COMMENTS_PER_PAGE);
    same_origin_next_url(client.base_url(), &raw)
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

const RERUN_CONSUMED_FILENAME: &str = "rerun_consumed.json";

fn rerun_consumed_key(repo: &str, pr: u64) -> String {
    format!("{}#{pr}", repo.to_ascii_lowercase())
}

fn load_rerun_consumed(
    state_dir: &std::path::Path,
) -> CaduceusResult<BTreeMap<String, DateTime<Utc>>> {
    let path = state_dir.join(RERUN_CONSUMED_FILENAME);
    if !path.exists() {
        return Ok(BTreeMap::new());
    }
    let raw = std::fs::read_to_string(&path).map_err(CaduceusError::Io)?;
    serde_json::from_str(&raw)
        .map_err(|err| CaduceusError::Other(format!("rerun consumed watermark parse: {err}")))
}

fn record_rerun_consumed(
    state_dir: &std::path::Path,
    consumed: &mut BTreeMap<String, DateTime<Utc>>,
    repo: &str,
    pr: u64,
    created_at: DateTime<Utc>,
) -> CaduceusResult<()> {
    let key = rerun_consumed_key(repo, pr);
    match consumed.get(&key) {
        Some(prev) if *prev >= created_at => return Ok(()),
        _ => {}
    }
    consumed.insert(key, created_at);
    let path = state_dir.join(RERUN_CONSUMED_FILENAME);
    let bytes = serde_json::to_vec_pretty(consumed).map_err(|err| {
        CaduceusError::Other(format!("rerun consumed watermark serialise: {err}"))
    })?;
    crate::infra::install::atomic_write_0600(&path, &bytes)
}

// True when this `(repo, pr)` already recorded a successful rerun
// enqueue at or after the comment's `created_at`. A comment whose
// `created_at` is unknown is never assumed consumed.
fn trigger_already_consumed(
    consumed: &BTreeMap<String, DateTime<Utc>>,
    repo: &str,
    pr: u64,
    comment_created_at: Option<DateTime<Utc>>,
) -> bool {
    match comment_created_at {
        None => false,
        Some(created_at) => consumed
            .get(&rerun_consumed_key(repo, pr))
            .is_some_and(|recorded| *recorded >= created_at),
    }
}

fn row_ineligible_for_rerun(row: &PullRequestDetail, draft_pull_requests: bool) -> bool {
    row.state.as_deref() != Some("open")
        || row.merged == Some(true)
        || (row.draft && !draft_pull_requests)
}

/// Trusted-comment re-review listener.
///
/// An empty allowlist disables polling. Otherwise, reuse discovery's
/// PR list and scan each open PR's issue comments for the
/// configured `rerun_command`. A matching line from an allowlisted
/// author enqueues an explicit re-review of the CURRENT head SHA
/// (fetched via the single-PR endpoint at trigger time — the
/// head may have moved since the comment was posted; the explicit
/// review is for the head at enqueue time). Untrusted authors
/// are ignored with `review_rerun_skipped_untrusted`.
///
/// Exactly-once per trigger comment: a comment whose `created_at`
/// is at or before the persisted `rerun_consumed.json` watermark
/// already fired and is skipped (`skipped_no_trigger`); matching
/// comments are scanned NEWEST-first so a consumed older trigger
/// cannot shadow a fresh one. A fresh trusted trigger whose review
/// is already `InProgress`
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
/// repo is skipped once per tick across both passes.
#[allow(clippy::too_many_arguments)] // rerun + PR-surface circuit
pub(crate) async fn poll_rerun_step(
    repos: &[String],
    client: &Client,
    cfg: &Config,
    review_store: &ReviewStore,
    runner: &GitRunner,
    resolve_remote: &dyn Fn(&str, &str) -> CaduceusResult<String>,
    resolve_fork_remote: &ForkRemoteResolver,
    circuit: Option<&Mutex<CircuitStore>>,
    clock: &dyn Clock,
    cache: &mut PrListCache,
) -> CaduceusResult<ReviewRerunStats> {
    let ar = match cfg.review() {
        Some(ar) => ar,
        // Whole step gated on the presence of the `review:` block —
        // trusted-comment re-review is meaningless without the
        // review engine running.
        None => return Ok(ReviewRerunStats::default()),
    };

    if cfg.feedback_author_allowlist.is_empty() {
        return Ok(ReviewRerunStats::default());
    }

    // Consumed-trigger watermark: only a successful rerun enqueue
    // records a comment. A store/file read failure is step-level.
    let mut consumed = load_rerun_consumed(&review_store.state_dir())?;

    let mut stats = ReviewRerunStats::default();
    let mut exhausted_repos = 0u32;
    let mut last_rate_limited: Option<CaduceusError> = None;
    let mut exhausted_buckets: HashSet<String> = HashSet::new();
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

        let now = clock.now();
        let bucket = client.rate_limit_bucket(&RepositoryId {
            owner: owner.to_string(),
            repo: name.to_string(),
        });
        if exhausted_buckets.contains(&bucket) {
            exhausted_repos += 1;
            continue;
        }
        let tier = client.rate_limit_budget_tier(owner, name, now);
        if matches!(
            tier,
            RateLimitBudgetTier::Conserve
                | RateLimitBudgetTier::ReserveForPublish
                | RateLimitBudgetTier::Exhausted
        ) {
            client.warn_rate_limit_shed(
                owner,
                name,
                now,
                tier,
                "skipping rerun comment scan for this repository",
            );
            if tier == RateLimitBudgetTier::Exhausted {
                exhausted_repos += 1;
                exhausted_buckets.insert(bucket.clone());
            }
            continue;
        }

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
        .await
        {
            Ok(RepoList::Pulls(pulls)) => {
                stats.repos_scanned += 1;
                pulls
            }
            Ok(RepoList::SkippedOpen) => {
                stats.repos_circuit_open += 1;
                continue;
            }
            Ok(RepoList::FailedTransient) => {
                stats.failed_repos += 1;
                continue;
            }
            Err(err @ CaduceusError::RateLimited { .. }) => {
                last_rate_limited = Some(err);
                exhausted_repos += 1;
                exhausted_buckets.insert(client.rate_limit_bucket(&RepositoryId {
                    owner: owner.to_string(),
                    repo: name.to_string(),
                }));
                continue;
            }
            Err(err) => return Err(err),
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

            if row_ineligible_for_rerun(row, ar.draft_pull_requests) {
                stats.skipped_no_trigger += 1;
                continue;
            }

            // 1. Comment scan (bounded pagination). Per-PR tier:
            //    HTTP errors log + count + continue.
            let comments = match list_pr_comments(client, owner, name, pr_number).await {
                Ok(comments) => comments,
                Err(err @ CaduceusError::RateLimited { .. }) => {
                    last_rate_limited = Some(err);
                    exhausted_repos += 1;
                    exhausted_buckets.insert(client.rate_limit_bucket(&RepositoryId {
                        owner: owner.to_string(),
                        repo: name.to_string(),
                    }));
                    break;
                }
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
            //    enqueue) AND trusted AND not bot-authored.
            //    Consumed comments are skipped silently — they already
            //    fired. An untrusted FRESH comment is skipped WITH the
            //    untrusted event and a bot-authored FRESH comment
            //    WITH the bot event; neither blocks an older
            //    trusted fresh trigger.
            let mut trigger: Option<&PrComment> = None;
            let mut skip_seen = false;
            for comment in matching.iter().rev() {
                if trigger_already_consumed(&consumed, repo, pr_number, comment.created_at) {
                    // Newest consumed ⇒ every older matching comment is
                    // consumed too (older `created_at` ≤ newest ≤ the
                    // `rerun_consumed.json` watermark); nothing left to fire.
                    break;
                }
                if is_bot_authored(comment) {
                    // Bot-authored comments never count as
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

            // 4. Resolve the CURRENT head/base at trigger time.
            //    A 404 (gone PR) surfaces as `Ok(None)` — log and skip.
            let current = match fetch_pull_request(client, owner, name, pr_number).await {
                Ok(current) => current,
                Err(err @ CaduceusError::RateLimited { .. }) => {
                    last_rate_limited = Some(err);
                    exhausted_repos += 1;
                    exhausted_buckets.insert(client.rate_limit_bucket(&RepositoryId {
                        owner: owner.to_string(),
                        repo: name.to_string(),
                    }));
                    break;
                }
                Err(err) => return Err(err),
            };
            let Some(current) = current else {
                warn!(
                    target: "caduceus",
                    repo = repo,
                    pr = pr_number,
                    "review rerun: PR gone; skipping"
                );
                stats.failed_prs += 1;
                continue;
            };
            if row_ineligible_for_rerun(&current, ar.draft_pull_requests) {
                stats.skipped_no_trigger += 1;
                continue;
            }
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

            let repository_id = RepositoryId {
                owner: owner.to_string(),
                repo: name.to_string(),
            };
            let fork = classify_fork(&current);
            let (target, fork_prepared) = if fork.passes() {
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
                        match BareMirror::ensure(runner, cfg, owner, name, &remote, base_ref).await
                        {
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
                match prepare_review_target(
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
                    Ok(target) => (target, None),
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
                }
            } else {
                let head_repo = fork.head_repo_identity().map(str::to_string);
                let base_identity = current
                    .base
                    .as_ref()
                    .and_then(|b| b.repo.as_ref())
                    .and_then(|r| r.full_name.as_deref());
                let base_allowed = base_identity.is_some_and(|identity| {
                    ar.fork_policy
                        .as_ref()
                        .is_some_and(|p| p.is_allowed(identity))
                });
                let Some(head_repo) = head_repo.filter(|_| base_allowed) else {
                    crate::github::fork_gate::emit_fork_gate_skip(
                        repo,
                        pr_number,
                        fork.head_repo_identity(),
                    );
                    continue;
                };
                let Some(fork_url) = resolve_fork_remote(&repository_id, &head_repo).await else {
                    warn!(
                        target: "caduceus",
                        repo = repo,
                        pr = pr_number,
                        fork_repo = head_repo,
                        "review rerun: fork remote unresolvable; skipping PR"
                    );
                    stats.failed_prs += 1;
                    continue;
                };
                let base_url = match resolve_remote(owner, name) {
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
                match prepare_fork_review_target(
                    runner,
                    review_store,
                    &repository_id,
                    pr_number,
                    head_sha,
                    base_sha,
                    base_ref,
                    &head_repo,
                    &fork_url,
                    &base_url,
                )
                .await
                {
                    Ok(prepared) => (prepared.target.clone(), Some(prepared)),
                    Err(err) => {
                        warn!(
                            target: "caduceus",
                            error = %err,
                            repo = repo,
                            pr = pr_number,
                            "review rerun: fork admission failed; skipping PR"
                        );
                        stats.failed_prs += 1;
                        continue;
                    }
                }
            };

            // 8. Explicit enqueue (dedup bypass). Store-write
            //    errors are step-level.
            match review_store
                .enqueue_review_with_reason(&target, EnqueueReason::ExplicitUserRequest)
            {
                Ok(ReviewEnqueueOutcome::Inserted) => {
                    emit_rerun_requested(repo, pr_number, &trigger.author, head_sha);
                    stats.enqueued += 1;
                    if let Some(created_at) = trigger.created_at {
                        record_rerun_consumed(
                            &review_store.state_dir(),
                            &mut consumed,
                            repo,
                            pr_number,
                            created_at,
                        )?;
                    }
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
                Err(err) => {
                    if let Some(prepared) = &fork_prepared {
                        cleanup_failed_fork_admission(
                            runner,
                            review_store,
                            &prepared.quarantine,
                            prepared.adopted,
                            &repository_id,
                            pr_number,
                            head_sha,
                        )
                        .await;
                    }
                    return Err(err);
                }
            }
        }
    }
    if let Some(err) =
        rerun_rate_limited_if_spent(repos, client, clock, exhausted_repos, last_rate_limited)
    {
        return Err(err);
    }
    Ok(stats)
}

fn rerun_rate_limited_if_spent(
    repos: &[String],
    client: &Client,
    clock: &dyn Clock,
    exhausted_repos: u32,
    last_rate_limited: Option<CaduceusError>,
) -> Option<CaduceusError> {
    if exhausted_repos == 0 {
        return None;
    }
    let now = clock.now();
    let valid: Vec<(&str, &str)> = repos
        .iter()
        .filter_map(|repo| repo.split_once('/'))
        .collect();
    if valid.is_empty() {
        return last_rate_limited;
    }
    let any_open = valid.iter().any(|(owner, name)| {
        client.rate_limit_budget_tier(owner, name, now) != RateLimitBudgetTier::Exhausted
    });
    if any_open && (exhausted_repos as usize) < valid.len() {
        return None;
    }
    let mut reset_at = u64::MAX;
    let mut limit = None;
    for (owner, name) in &valid {
        if client.rate_limit_budget_tier(owner, name, now) != RateLimitBudgetTier::Exhausted {
            continue;
        }
        reset_at = reset_at.min(client.rate_limit_reset_after(owner, name, now));
        if limit.is_none() {
            limit = client
                .rate_limit_for_repo_at(owner, name, now)
                .and_then(|info| info.limit);
        }
    }
    if reset_at == u64::MAX {
        if let Some(CaduceusError::RateLimited {
            reset_at: live_reset,
            limit: live_limit,
            ..
        }) = last_rate_limited
        {
            return Some(CaduceusError::RateLimited {
                reset_at: live_reset,
                remaining: 0,
                limit: live_limit,
            });
        }
        reset_at = 60;
    }
    Some(CaduceusError::RateLimited {
        reset_at,
        remaining: 0,
        limit,
    })
}

/// Public test seam: the listener step. Same body as
/// `poll_rerun_step` with the circuit disabled and a fresh cache.
#[cfg(feature = "test-seams")]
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
    let resolve_fork_remote: &ForkRemoteResolver =
        &|_repository, _head_repo| Box::pin(async { None });
    poll_rerun_step(
        repos,
        client,
        cfg,
        review_store,
        runner,
        resolve_remote,
        resolve_fork_remote,
        None,
        &clock,
        &mut cache,
    )
    .await
}

/// Extended test seam: same as [`poll_rerun_step_for_tests`] with a
/// fork-remote resolver for quarantine-path reruns.
#[cfg(feature = "test-seams")]
pub async fn poll_rerun_step_for_tests_with_fork(
    repos: &[String],
    client: &Client,
    cfg: &Config,
    review_store: &ReviewStore,
    runner: &GitRunner,
    resolve_remote: &dyn Fn(&str, &str) -> CaduceusResult<String>,
    resolve_fork_remote: &ForkRemoteResolver,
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
        resolve_fork_remote,
        None,
        &clock,
        &mut cache,
    )
    .await
}

/// Extended test seam: injectable PR-surface circuit, clock, and
/// shared list cache (for the list-once and circuit lifecycle tests).
#[allow(clippy::too_many_arguments)] // mirrors poll_rerun_step
#[cfg(feature = "test-seams")]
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
    let resolve_fork_remote: &ForkRemoteResolver =
        &|_repository, _head_repo| Box::pin(async { None });
    poll_rerun_step(
        repos,
        client,
        cfg,
        review_store,
        runner,
        resolve_remote,
        resolve_fork_remote,
        circuit,
        clock,
        cache,
    )
    .await
}

#[cfg(test)]
#[path = "../../../tests/daemon/review_rerun_test.rs"]
mod tests;
