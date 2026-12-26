//! Sticky-comment publication: the four gone-states plus the
//! hybrid notify lane.

use serde::Deserialize;

use crate::github::merge_detect::MergeStatus;
use crate::github::pr::{create_pr_comment, update_pr_comment};
use crate::github::{check_voice_or_error, Client, VoiceChannel, ACCEPT_VALUE};
use crate::infra::config::{Config, PublicationMode};
use crate::infra::error::{CaduceusError, CaduceusResult};
use crate::review::{ReviewState, Verdict};

use super::marker::{
    find_sticky_comment_by_marker_for_identity, marker_for_generation,
    notify_marker_for_generation, resolve_adoption_identity, AdoptionIdentity, MarkerTarget,
    MarkerUserWire,
};
use super::render_v3::{render_sticky_comment_v3, RenderInputV3};

/// Why a publication did or did not touch GitHub. Drives the
/// finalizer's FSM transitions and event emission.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StickyOutcome {
    /// First-time create OR update by id. Carries the comment id the
    /// finalizer must persist into `ReviewState.sticky_comment_id`.
    Published { comment_id: u64 },
    /// The rendered body was byte-identical to the existing comment;
    /// no PATCH was sent (idempotent re-finalization, AC1). The finalizer
    /// still persists `comment_id` — the crash-heal adoption path can
    /// return `Unchanged` for an id that was never persisted.
    Unchanged { comment_id: u64 },
    /// Gone-state A: comment PATCH 404 (deleted by a human) → marker
    /// search → adopt-or-create-new. Carries the NEW comment
    /// id; the finalizer persists it, replacing the stale id. A crash
    /// between create and id-persist self-heals because the next
    /// `publish_v3` run finds the marker via
    /// [`super::marker::find_sticky_comment_by_marker`] (AC3).
    CommentGoneRecreated { new_comment_id: u64 },
    /// Gone-state B: PR lookup 404. Quiet skip; NEVER recreate (AC4).
    PrNotFound,
    /// Gone-state C: PR closed without merge. Quiet skip + event
    /// (emitted by); the historical result remains persisted (AC4).
    PrClosedUnmerged,
    /// Gone-state D: PR merged and `cancel_on_merge` is on. Quiet
    /// skip + event; history and any prior sticky comment remain.
    PrMerged,
    /// Reserved for the finalizer: the merge was detected after
    /// the stale-generation guard suppressed the publication.
    /// `publish_v3` returns [`StickyOutcome::PrMerged`] for the live
    /// cancel-on-merge path instead.
    PrMergedSuppressed,
    /// Reserved for the finalizer: the completing run's generation
    /// is older than the current `ReviewState.review_generation`.
    /// `publish_v3` does not own the suppression decision; it only
    /// surfaces the state the finalizer needs.
    SuppressedStaleGeneration,
}

/// One comment body from `GET /issues/comments/{id}` — the idempotency
/// compare input.
#[derive(Debug, Deserialize)]
struct CommentBodyWire {
    body: Option<String>,
    #[serde(default)]
    user: Option<MarkerUserWire>,
}

/// Fetch a comment's current body and author login. A 404
/// surfaces as [`CaduceusError::GitHubApi { status: 404, .. }`]
/// (gone-state A).
async fn fetch_comment_wire(
    client: &Client,
    owner: &str,
    repo: &str,
    comment_id: u64,
) -> CaduceusResult<(String, Option<String>)> {
    let path = format!("/repos/{owner}/{repo}/issues/comments/{comment_id}");
    let response = client.get(&path, ACCEPT_VALUE).await?;
    let wire: CommentBodyWire = serde_json::from_slice(&response.body).map_err(|err| {
        CaduceusError::Other(format!("comment {comment_id} body JSON parse: {err}"))
    })?;
    Ok((wire.body.unwrap_or_default(), wire.user.map(|u| u.login)))
}

/// Fetch a comment's current body (author-discarding twin of
/// [`fetch_comment_wire`] for lanes with no identity filter).
async fn fetch_comment_body(
    client: &Client,
    owner: &str,
    repo: &str,
    comment_id: u64,
) -> CaduceusResult<String> {
    Ok(fetch_comment_wire(client, owner, repo, comment_id).await?.0)
}

/// Publish (or re-publish) the canonical v3 sticky comment for one
/// review (AC1–AC4): identical gone-state/voice/marker machinery
/// over the canonical v3 rendered body, in [`publish_body`].
///
/// * `state` is the current [`ReviewState`] (authoritative
///   `sticky_comment_id`, if any). The store is NOT written here — the
///   returned [`StickyOutcome`] carries the id the finalizer must
///   persist, keeping the `review_generation` CAS guard at the
///   finalizer.
/// * `input` carries the review + SHAs (consumed by the pure renderer).
/// * `pr_state` is the PR's current lifecycle (from
///   `poll_pr_merge_status`) — the caller resolves it once before
///   calling, so this function owns no merge-detection retry loop.
///
/// Flow (in [`publish_body`]): gone-states B/C/D are classified
/// first (quiet skips, no HTTP); the publication mode then picks
/// the `update` / `new_comment` / `update_notify_on_change` lane,
/// with gone-state A recovery via marker search and crash-heal
/// adoption of an unpersisted create.
#[allow(clippy::too_many_arguments)] // plan surface: fixed 8-arg contract
pub async fn publish_v3(
    client: &Client,
    cfg: &Config,
    owner: &str,
    repo: &str,
    pr_number: u64,
    state: &ReviewState,
    input: &RenderInputV3<'_>,
    pr_state: MergeStatus,
) -> CaduceusResult<StickyOutcome> {
    let body = render_sticky_comment_v3(input);
    publish_body(
        client,
        cfg,
        owner,
        repo,
        pr_number,
        state,
        &body,
        input.publication_mode,
        input.review_generation,
        input.review.verdict,
        pr_state,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn publish_body(
    client: &Client,
    cfg: &Config,
    owner: &str,
    repo: &str,
    pr_number: u64,
    state: &ReviewState,
    body: &str,
    publication_mode: PublicationMode,
    generation: u64,
    verdict: Verdict,
    pr_state: MergeStatus,
) -> CaduceusResult<StickyOutcome> {
    // Gone-states B/C/D classification (as in the pre-refactor
    // `publish`): quiet skips with zero HTTP.
    match pr_state {
        MergeStatus::NotFound => return Ok(StickyOutcome::PrNotFound),
        MergeStatus::ClosedWithoutMerge => return Ok(StickyOutcome::PrClosedUnmerged),
        MergeStatus::Merged { .. } if crate::infra::config::cancel_on_merge(cfg) => {
            return Ok(StickyOutcome::PrMerged);
        }
        MergeStatus::Merged { .. } | MergeStatus::StillOpen => {}
    }

    // Public-voice gate BEFORE any HTTP (the wrappers gate
    // again internally, but the marker search and body compare below
    // are GETs, so the explicit gate here guarantees zero network
    // traffic for a rejected body).
    check_voice_or_error(body, cfg, VoiceChannel::Comment)?;
    // S3.4a: resolve the publishing identity once; every
    // adoption decision below is filtered by it.
    let identity = resolve_adoption_identity(client).await?;
    let sticky_outcome = match publication_mode {
        // New-comment mode: a FRESH comment per review
        // generation; historical comments are never edited. The
        // gen-scoped marker search is the only adoption path —
        // `sticky_comment_id` is ignored for targeting because it
        // points at generation N-1's comment (the id-first path would
        // overwrite history). Exactly-once per generation: a byte-
        // identical re-publish of gen N adopts the existing gen-N
        // comment as `Unchanged`; a deleted gen-N comment is
        // recreated (gone-state A) while older generations stay as-is.
        PublicationMode::NewComment => {
            let target = MarkerTarget::Generation(generation);
            match find_sticky_comment_by_marker_for_identity(
                client, owner, repo, pr_number, target, &identity,
            )
            .await?
            {
                Some(id) => match fetch_comment_body(client, owner, repo, id).await {
                    Ok(existing) if existing == body => {
                        Ok(StickyOutcome::Unchanged { comment_id: id })
                    }
                    Ok(_) => {
                        apply_update(
                            client, cfg, owner, repo, pr_number, id, body, target, &identity,
                        )
                        .await
                    }
                    Err(CaduceusError::GitHubApi { status: 404, .. }) => {
                        recreate_after_comment_gone(
                            client,
                            cfg,
                            owner,
                            repo,
                            pr_number,
                            body,
                            Some(id),
                            target,
                            &identity,
                        )
                        .await
                    }
                    Err(err) => Err(err),
                },
                None => {
                    let new_id =
                        create_pr_comment(client, cfg, owner, repo, pr_number, body).await?;
                    Ok(StickyOutcome::Published { comment_id: new_id })
                }
            }
        }
        PublicationMode::Update | PublicationMode::UpdateNotifyOnChange => {
            // S3.4a: the authoritative id is usable only when its
            // author matches the publishing identity. A
            // PAT-authored sticky under App identity is orphaned
            // by design (never adopted/edited/deleted) and falls
            // through to the filtered marker search / create-new
            // supersession below.
            let mut recreated: Option<StickyOutcome> = None;
            let authoritative = match state.sticky_comment_id {
                Some(id) => match fetch_comment_wire(client, owner, repo, id).await {
                    Ok((existing, author)) if identity.allows_author(author.as_deref()) => {
                        Some((id, existing))
                    }
                    Ok(_) => None,
                    Err(CaduceusError::GitHubApi { status: 404, .. }) => {
                        // Gone-state A: recreate, then fall
                        // through to the hybrid notify lane
                        // below — an early return here would
                        // skip verdict-flip notify.
                        recreated = Some(
                            recreate_after_comment_gone(
                                client,
                                cfg,
                                owner,
                                repo,
                                pr_number,
                                body,
                                Some(id),
                                MarkerTarget::Latest,
                                &identity,
                            )
                            .await?,
                        );
                        None
                    }
                    Err(err) => return Err(err),
                },
                None => None,
            };
            match recreated {
                Some(outcome) => Ok(outcome),
                None => match authoritative {
                    Some((id, existing)) if existing == body => {
                        Ok(StickyOutcome::Unchanged { comment_id: id })
                    }
                    Some((id, _)) => {
                        apply_update(
                            client,
                            cfg,
                            owner,
                            repo,
                            pr_number,
                            id,
                            body,
                            MarkerTarget::Latest,
                            &identity,
                        )
                        .await
                    }
                    None => {
                        match find_sticky_comment_by_marker_for_identity(
                            client,
                            owner,
                            repo,
                            pr_number,
                            MarkerTarget::Latest,
                            &identity,
                        )
                        .await?
                        {
                            Some(id) => {
                                // Crash-heal adoption (AC3): a prior create succeeded
                                // but the id was never persisted. PATCH the adopted
                                // id — no duplicate is created.
                                match fetch_comment_body(client, owner, repo, id).await {
                                    Ok(existing) if existing == body => {
                                        Ok(StickyOutcome::Unchanged { comment_id: id })
                                    }
                                    Ok(_) => {
                                        apply_update(
                                            client,
                                            cfg,
                                            owner,
                                            repo,
                                            pr_number,
                                            id,
                                            body,
                                            MarkerTarget::Latest,
                                            &identity,
                                        )
                                        .await
                                    }
                                    Err(CaduceusError::GitHubApi { status: 404, .. }) => {
                                        recreate_after_comment_gone(
                                            client,
                                            cfg,
                                            owner,
                                            repo,
                                            pr_number,
                                            body,
                                            Some(id),
                                            MarkerTarget::Latest,
                                            &identity,
                                        )
                                        .await
                                    }
                                    Err(err) => Err(err),
                                }
                            }
                            None => {
                                let new_id =
                                    create_pr_comment(client, cfg, owner, repo, pr_number, body)
                                        .await?;
                                Ok(StickyOutcome::Published { comment_id: new_id })
                            }
                        }
                    }
                },
            }
        }
    };
    let sticky_outcome = sticky_outcome?;

    // Hybrid notify lane: runs only when the verdict changed vs
    // the previous *published* generation, read from
    // `last_published_verdict` (set only at publish-terminal
    // save). `last_verdict` cannot serve: the completion step
    // overwrites it with the current verdict before publication
    // (per_review persist-before-terminal), so by publish time it
    // always equals `verdict` and the lane would never fire.
    // First publication (`None`) always notifies. Runs after the
    // sticky lane so a retry finds the sticky byte-identical
    // (`Unchanged`) and only the notify create repeats; the
    // notify lane's own gen-exact adoption makes that create
    // exactly-once across crashes.
    if publication_mode == PublicationMode::UpdateNotifyOnChange
        && state.last_published_verdict != Some(verdict)
    {
        publish_notify_comment(
            client, cfg, owner, repo, pr_number, body, generation, &identity,
        )
        .await?;
    }
    Ok(sticky_outcome)
}

/// Hybrid notify lane: publish the full rendered body as a fresh
/// comment under the notify marker for `generation`, exactly
/// once. Gen-exact adoption mirrors `new_comment`: an existing
/// notify comment with a byte-identical body is left alone, a
/// differing one is PATCHed, a deleted one (404) is recreated,
/// and absence creates fresh. Historical notify comments are
/// never touched.
#[allow(clippy::too_many_arguments)] // fixed helper surface
async fn publish_notify_comment(
    client: &Client,
    cfg: &Config,
    owner: &str,
    repo: &str,
    pr_number: u64,
    body: &str,
    generation: u64,
    identity: &AdoptionIdentity,
) -> CaduceusResult<()> {
    let notify_body = body.replace(
        &marker_for_generation(generation),
        &notify_marker_for_generation(generation),
    );
    let target = MarkerTarget::NotifyGeneration(generation);
    match find_sticky_comment_by_marker_for_identity(
        client, owner, repo, pr_number, target, identity,
    )
    .await?
    {
        Some(id) => match fetch_comment_body(client, owner, repo, id).await {
            Ok(existing) if existing == notify_body => Ok(()),
            Ok(_) => match update_pr_comment(client, cfg, owner, repo, id, &notify_body).await {
                Ok(()) => Ok(()),
                Err(CaduceusError::GitHubApi {
                    status: status @ (403 | 404),
                    ..
                }) => {
                    if status == 403 {
                        tracing::warn!(
                            owner,
                            repo,
                            pr_number,
                            comment_id = id,
                            "notify comment PATCH returned 403; creating a new notify comment"
                        );
                    }
                    create_pr_comment(client, cfg, owner, repo, pr_number, &notify_body).await?;
                    Ok(())
                }
                Err(err) => Err(err),
            },
            Err(CaduceusError::GitHubApi { status: 404, .. }) => {
                create_pr_comment(client, cfg, owner, repo, pr_number, &notify_body).await?;
                Ok(())
            }
            Err(err) => Err(err),
        },
        None => {
            create_pr_comment(client, cfg, owner, repo, pr_number, &notify_body).await?;
            Ok(())
        }
    }
}

/// PATCH an existing (authoritative or adopted) comment id.
/// A 404 routes to gone-state A recovery; a permission 403 falls
/// back to creating a new comment so an uneditable adopted
/// comment cannot wedge publication. Everything else propagates.
#[allow(clippy::too_many_arguments)] // fixed 8-arg internal surface
async fn apply_update(
    client: &Client,
    cfg: &Config,
    owner: &str,
    repo: &str,
    pr_number: u64,
    comment_id: u64,
    body: &str,
    target: MarkerTarget,
    identity: &AdoptionIdentity,
) -> CaduceusResult<StickyOutcome> {
    match update_pr_comment(client, cfg, owner, repo, comment_id, body).await {
        Ok(()) => Ok(StickyOutcome::Published { comment_id }),
        Err(CaduceusError::GitHubApi { status: 404, .. }) => {
            recreate_after_comment_gone(
                client,
                cfg,
                owner,
                repo,
                pr_number,
                body,
                Some(comment_id),
                target,
                identity,
            )
            .await
        }
        Err(CaduceusError::GitHubApi { status: 403, .. }) => {
            tracing::warn!(
                owner,
                repo,
                pr_number,
                comment_id,
                "comment PATCH returned 403; falling back to creating a new comment"
            );
            let new_id = create_pr_comment(client, cfg, owner, repo, pr_number, body).await?;
            Ok(StickyOutcome::Published { comment_id: new_id })
        }
        Err(err) => Err(err),
    }
}

/// Gone-state A recovery (row A): the comment id is stale
/// (deleted by a human). Search the marker (bounded pages, using
/// the caller's [`MarkerTarget`]); adopt the found comment via
/// PATCH — never create a duplicate when adoption is possible —
/// otherwise create a new one. Either way the caller gets
/// `CommentGoneRecreated` with the id to persist. A single
/// recovery pass: if the adopted PATCH 404s or 403s, fall
/// through to create-new; if the create fails, the error
/// propagates for retryable-failure handling.
#[allow(clippy::too_many_arguments)] // fixed 8-arg internal surface
async fn recreate_after_comment_gone(
    client: &Client,
    cfg: &Config,
    owner: &str,
    repo: &str,
    pr_number: u64,
    body: &str,
    failed_id: Option<u64>,
    target: MarkerTarget,
    identity: &AdoptionIdentity,
) -> CaduceusResult<StickyOutcome> {
    let found = find_sticky_comment_by_marker_for_identity(
        client, owner, repo, pr_number, target, identity,
    )
    .await?;
    match found {
        Some(id) if Some(id) != failed_id => {
            match update_pr_comment(client, cfg, owner, repo, id, body).await {
                Ok(()) => Ok(StickyOutcome::CommentGoneRecreated { new_comment_id: id }),
                Err(CaduceusError::GitHubApi {
                    status: status @ (403 | 404),
                    ..
                }) => {
                    if status == 403 {
                        tracing::warn!(
                            owner,
                            repo,
                            pr_number,
                            comment_id = id,
                            "adopted comment PATCH returned 403 during recovery; creating a new comment"
                        );
                    }
                    let new_id =
                        create_pr_comment(client, cfg, owner, repo, pr_number, body).await?;
                    Ok(StickyOutcome::CommentGoneRecreated {
                        new_comment_id: new_id,
                    })
                }
                Err(err) => Err(err),
            }
        }
        _ => {
            let new_id = create_pr_comment(client, cfg, owner, repo, pr_number, body).await?;
            Ok(StickyOutcome::CommentGoneRecreated {
                new_comment_id: new_id,
            })
        }
    }
}
