//! Check Runs lane executor: after the sticky
//! publication reaches a terminal save, create/adopt the advisory
//! `caduceus-review` check run for the reviewed head and complete
//! it with the derived outcome. Also owns the cross-tick lane scan
//! (crash windows) and the once-per-process startup orphan sweep.
//!
//! Sticky-first isolation is normative: lane failures never
//! change the publication outcome, never write publication fields,
//! and never retry inline — retries persist FSM backoff and the
//! next due tick/scan re-enters. Creation is adopt-first, never a
//! blind POST. Errors map through the A1b client's pinned
//! `class()`/`retry_after()` surface in exactly one place here:
//! quota exhaustion arrives typed as a rate limit (Retryable),
//! bare 403 stays Forbidden (see the tick error map below).

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use chrono::{DateTime, Utc};
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

use crate::github::check_run::{
    complete_check_run, create_or_adopt, get_check_run, list_adopt, supersede_complete,
    AdoptOutcome, CheckClientError, CheckRunOutput, CheckRunTimestamps, CreateOutcome,
    CHECK_OUTPUT_MAX_BYTES,
};
use crate::github::{poll_pr_head_fork_status, Client, PrHeadForkStatus};
use crate::infra::config::token::AuthResolution;
use crate::infra::config::{checks_enabled, review_conclusion_map, Config};
use crate::infra::error::CaduceusError;
use crate::review::check_outcome::{derive_check_outcome, findings_in_severity_order};
use crate::review::finalize::truncate_error;
use crate::review::finalize::DueCheckPublication;
use crate::review::sticky_comment::{neutralised, render_spend_block};
use crate::review::{
    parse_review_result_any, transition, CheckConclusion, CheckEffect, CheckEvent, CheckFields,
    CheckLaneErrorClass, CheckOutcome, ConclusionMap, Finding, RepositoryId, Review, ReviewState,
    RunMeta, REVIEW_SCHEMA_VERSION_V1,
};
use crate::state::review::ReviewStore;

/// Lane event: a check run was created or adopted and bound.
pub const EVENT_CHECK_CREATED: &str = "review_check_created";
/// Lane event: a check run completed with its derived conclusion.
pub const EVENT_CHECK_COMPLETED: &str = "review_check_completed";
/// Lane event: the lane abandoned this run (sticky unaffected).
pub const EVENT_CHECK_ABANDONED: &str = "review_check_abandoned";
/// Lane event: a run was supersede-completed (or locally superseded).
pub const EVENT_CHECK_SUPERSEDED: &str = "review_check_superseded";
/// Lane event: a lane HTTP operation failed; retry persisted.
pub const EVENT_CHECK_RETRY_SCHEDULED: &str = "review_check_retry_scheduled";

// Lane context (per-poll-pass gates + counters)

/// Why the lane is disabled for this pass.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LaneGateReason {
    /// `review.checks_enabled: false`.
    FlagOff,
    /// Static-token auth (checks require App auth).
    StaticAuth,
    /// `github_app` configured but auth resolution failed.
    BrokenApp,
}

/// Lane counters accumulated across one poll pass (interior
/// atomics so `finalize_review` can fold F4 results without
/// changing its outcome type).
#[derive(Debug, Default)]
pub struct LaneCounters {
    pub created: AtomicU64,
    pub completed: AtomicU64,
    pub retried: AtomicU64,
    pub abandoned: AtomicU64,
    pub superseded: AtomicU64,
}

impl LaneCounters {
    fn inc_created(&self) {
        self.created.fetch_add(1, Ordering::Relaxed);
    }
    fn inc_completed(&self) {
        self.completed.fetch_add(1, Ordering::Relaxed);
    }
    fn inc_retried(&self) {
        self.retried.fetch_add(1, Ordering::Relaxed);
    }
    fn inc_abandoned(&self) {
        self.abandoned.fetch_add(1, Ordering::Relaxed);
    }
    fn inc_superseded(&self) {
        self.superseded.fetch_add(1, Ordering::Relaxed);
    }
    /// Point-in-time totals for stats folding.
    pub fn snapshot(&self) -> LaneCounterSnapshot {
        LaneCounterSnapshot {
            check_created: self.created.load(Ordering::Relaxed) as u32,
            check_completed: self.completed.load(Ordering::Relaxed) as u32,
            check_retried: self.retried.load(Ordering::Relaxed) as u32,
            check_abandoned: self.abandoned.load(Ordering::Relaxed) as u32,
            check_superseded: self.superseded.load(Ordering::Relaxed) as u32,
        }
    }
}

/// Counter totals snapshot (folded into tick publication stats).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LaneCounterSnapshot {
    pub check_created: u32,
    pub check_completed: u32,
    pub check_retried: u32,
    pub check_abandoned: u32,
    pub check_superseded: u32,
}

/// Per-pass lane wiring context: resolved gates, the tick
/// cancellation token, the per-tick 403 latch, and counters.
/// Resolved once per poll pass (auth-plan resolution reads the
/// App PEM and logs, so it must not run per row).
pub struct LaneContext {
    gates_enabled: bool,
    gate_reason: Option<LaneGateReason>,
    cancellation: CancellationToken,
    forbidden_this_tick: AtomicBool,
    counters: LaneCounters,
}

impl std::fmt::Debug for LaneContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LaneContext")
            .field("gates_enabled", &self.gates_enabled)
            .field("gate_reason", &self.gate_reason)
            .field("forbidden_this_tick", &self.forbidden_this_tick())
            .field("counters", &self.counters())
            .finish_non_exhaustive()
    }
}

impl LaneContext {
    fn disabled(reason: LaneGateReason, cancellation: CancellationToken) -> Self {
        Self {
            gates_enabled: false,
            gate_reason: Some(reason),
            cancellation,
            forbidden_this_tick: AtomicBool::new(false),
            counters: LaneCounters::default(),
        }
    }

    fn enabled(cancellation: CancellationToken) -> Self {
        Self {
            gates_enabled: true,
            gate_reason: None,
            cancellation,
            forbidden_this_tick: AtomicBool::new(false),
            counters: LaneCounters::default(),
        }
    }

    /// Test context: gates on, fork posture unknown (polled
    /// per row), fresh never-cancelled token.
    #[cfg(feature = "test-seams")]
    pub fn enabled_for_tests() -> Self {
        Self::enabled(CancellationToken::new())
    }

    /// Test context: gates on with a caller-held token (cancel
    /// feeder pins pre-cancel or cancel mid-pass).
    #[cfg(feature = "test-seams")]
    pub fn enabled_for_tests_with_token(cancellation: CancellationToken) -> Self {
        Self::enabled(cancellation)
    }

    /// Test context: lane disabled (sticky-only behaviour).
    #[cfg(feature = "test-seams")]
    pub fn disabled_for_tests() -> Self {
        Self::disabled(LaneGateReason::FlagOff, CancellationToken::new())
    }

    /// Whether flag+auth gates pass (fork is evaluated per row).
    pub fn gates_enabled(&self) -> bool {
        self.gates_enabled
    }

    /// Disable reason, when gates are off.
    pub fn gate_reason(&self) -> Option<LaneGateReason> {
        self.gate_reason
    }

    /// Whether the App-authenticated PATCH path is available to
    /// the sweep (enabled, or flag-off with App auth intact).
    fn patch_capable(&self) -> bool {
        self.gate_reason != Some(LaneGateReason::StaticAuth)
            && self.gate_reason != Some(LaneGateReason::BrokenApp)
    }

    fn note_forbidden(&self) {
        self.forbidden_this_tick.store(true, Ordering::Relaxed);
    }

    fn forbidden_this_tick(&self) -> bool {
        self.forbidden_this_tick.load(Ordering::Relaxed)
    }

    /// Counter snapshot for stats folding at pass end.
    pub fn counters(&self) -> LaneCounterSnapshot {
        self.counters.snapshot()
    }
}

/// Resolve lane gates for one poll pass: `checks_enabled` first
/// (FlagOff), then App-auth resolution (StaticAuth/BrokenApp).
/// Exactly one auth resolution per pass.
pub fn resolve_lane_context(cfg: &Config, cancellation: CancellationToken) -> LaneContext {
    if !checks_enabled(cfg) {
        return LaneContext::disabled(LaneGateReason::FlagOff, cancellation);
    }
    match cfg.resolve_auth_plan(&crate::infra::config::token::OsEnv) {
        Ok(AuthResolution::App { .. }) => LaneContext::enabled(cancellation),
        Ok(AuthResolution::Static(_)) => {
            LaneContext::disabled(LaneGateReason::StaticAuth, cancellation)
        }
        Err(err) => {
            warn!(
                target: "caduceus",
                error = %err,
                "check lane disabled: GitHub App auth resolution failed; \
                 sticky publication unaffected"
            );
            LaneContext::disabled(LaneGateReason::BrokenApp, cancellation)
        }
    }
}

// Seed (finalize-time derivation snapshot)

/// What the lane pass completes with, derived at finalize time
/// from the persisted blob (or re-derived identically by the
/// scan). `None` derivation means ExecutionError.
#[derive(Clone, Debug)]
pub struct LaneSeed {
    /// `(outcome, has_fail)` when a review payload exists.
    pub derived: Option<(CheckOutcome, bool)>,
    /// Run start for the deadline predicate and check-run
    /// back-dating (v1 rows: `None` = never exceeded / omitted).
    pub started_at: Option<DateTime<Utc>>,
    /// Run finish for check-run `completed_at` back-dating
    /// (`None` omits the wire key).
    pub finished_at: Option<DateTime<Utc>>,
    /// Pre-rendered finding blocks in sticky severity order.
    pub finding_lines: Vec<String>,
    /// Pre-rendered spend block for the summary footer
    /// (`show_spend` + v3 meta only; `None` renders no footer).
    pub spend_footer: Option<String>,
    /// Coverage, verdict-scope, and incomplete-review block
    /// (`None` when the blob has neither).
    pub context_block: Option<String>,
}

impl LaneSeed {
    /// Well-formed no-review row seed.
    pub fn execution_error(
        started_at: Option<DateTime<Utc>>,
        finished_at: Option<DateTime<Utc>>,
    ) -> Self {
        Self {
            derived: None,
            started_at,
            finished_at,
            finding_lines: Vec::new(),
            spend_footer: None,
            context_block: None,
        }
    }

    fn outcome(&self) -> CheckOutcome {
        match &self.derived {
            Some((outcome, _)) => outcome.clone(),
            None => CheckOutcome::ExecutionError,
        }
    }

    fn has_fail(&self) -> bool {
        self.derived.as_ref().is_some_and(|(_, has_fail)| *has_fail)
    }
}

// Rendering (findings + spend footer, exact-byte capped)

fn finding_location(path: &Option<String>, line: Option<u32>, line_end: Option<u32>) -> String {
    match path {
        Some(path) => {
            // Model-cited paths are untrusted: neutralise like the
            // title/body, then strip code-span breakers (backtick,
            // CR/LF) so the path cannot escape its inline span.
            let redacted =
                crate::review::engine::static_analysis::redact_all_credential_patterns(path);
            let redacted = neutralised(&redacted)
                .replace('`', "'")
                .replace(['\n', '\r'], " ");
            match (line, line_end) {
                (Some(start), Some(end)) if end != start => format!("`{redacted}:{start}-{end}`"),
                (Some(start), _) => format!("`{redacted}:{start}`"),
                (None, _) => format!("`{redacted}`"),
            }
        }
        None => String::new(),
    }
}

/// One finding block: neutralised title/body (sticky lineage), so
/// model text cannot corrupt the check summary markdown.
fn finding_block(title: &str, body: &str, location: &str, remediation: &Option<String>) -> String {
    let mut block = format!("### {}\n\n{}", neutralised(title), neutralised(body));
    if !location.is_empty() {
        block.push_str(&format!("\n\n{location}"));
    }
    if let Some(remediation) = remediation {
        if !remediation.is_empty() {
            block.push_str(&format!(
                "\n\n**Remediation:** {}",
                neutralised(remediation)
            ));
        }
    }
    block
}

/// Render finding blocks for a v3 review in sticky severity order.
pub fn render_finding_lines(review: &Review) -> Vec<String> {
    findings_in_severity_order(&review.findings)
        .into_iter()
        .map(|f: &Finding| {
            finding_block(
                &f.title,
                &f.body,
                &finding_location(&f.path, f.line, f.line_end),
                &f.remediation,
            )
        })
        .collect()
}

/// Seed spend footer: rendered once per seed build when
/// `show_spend` is on, via the shared sticky extractor, so the
/// check summary appends it verbatim (exact-byte cap maths in
/// `build_summary` price the rendered string itself).
pub fn seed_spend_footer(meta: &RunMeta, show_spend: bool) -> Option<String> {
    show_spend.then(|| render_spend_block(meta))
}

// Historical coverage lines stay well under this; a longer
// extracted line is clipped so the reserved summary prefix
// cannot crowd out the verdict, marker, and footer.
const COVERAGE_LINE_MAX_BYTES: usize = 2_048;

fn count_word(n: usize, singular: &'static str, plural: &'static str) -> &'static str {
    if n == 1 {
        singular
    } else {
        plural
    }
}

fn clip_bytes(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    let mut keep = max_bytes;
    while keep > 0 && !text.is_char_boundary(keep) {
        keep -= 1;
    }
    &text[..keep]
}

fn render_structured_coverage(coverage: &crate::review::CoverageMeta) -> String {
    let mut out = format!(
        "**Coverage:** {} of {} {} reviewed ({} changed {} read via tools, {} {} read)",
        coverage.diffs_seen,
        coverage.reviewable,
        count_word(coverage.reviewable, "diff", "diffs"),
        coverage.deep_read_reviewable,
        count_word(coverage.deep_read_reviewable, "file", "files"),
        coverage.examined_paths,
        count_word(coverage.examined_paths, "path", "paths"),
    );
    if coverage.unseen > 0 {
        out.push_str(&format!(", {} unseen", coverage.unseen));
    }
    out.push_str(" · **Verdict scope:** ");
    if coverage.reviewable == 0 {
        out.push_str("skipped (no reviewable files)");
    } else if let Some(reason) = &coverage.partial_reason {
        out.push_str(&format!("partial ({})", neutralised(reason)));
    } else {
        out.push_str("clean over the examined set");
    }
    out
}

fn is_daemon_coverage_line(line: &str) -> bool {
    line.starts_with("**Coverage:** ") && line.contains(" · **Verdict scope:** ")
}

fn coverage_line_from_summary(summary: &str) -> Option<String> {
    let line = summary
        .lines()
        .rev()
        .find(|line| is_daemon_coverage_line(line))?;
    let scrubbed = neutralised(line);
    if scrubbed.is_empty() {
        None
    } else {
        Some(clip_bytes(&scrubbed, COVERAGE_LINE_MAX_BYTES).to_string())
    }
}

/// Coverage and incomplete-review context for the check summary.
/// Structured `meta.coverage` wins; historical rows fall back to
/// a daemon-authored coverage line. Tick-stable from the blob.
pub fn seed_check_context(review: &Review, meta: &RunMeta) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    if let Some(reason) = &meta.degraded_reason {
        let bare = crate::review::sticky_comment::bare_degraded_note(reason);
        if !bare.is_empty() {
            let note = format!("**Incomplete review:** {}", neutralised(bare));
            parts.push(clip_bytes(&note, COVERAGE_LINE_MAX_BYTES).to_string());
        }
    }
    let coverage = if let Some(structured) = &meta.coverage {
        Some(render_structured_coverage(structured))
    } else if meta.migrated_from_schema_version == Some(REVIEW_SCHEMA_VERSION_V1) {
        None
    } else {
        coverage_line_from_summary(&review.summary)
    };
    if let Some(line) = coverage {
        parts.push(line);
    }
    if parts.is_empty() {
        None
    } else {
        let joined = parts.join("\n\n");
        Some(clip_bytes(&joined, CHECK_OUTPUT_MAX_BYTES).to_string())
    }
}

const TRUNCATION_MARKER: &str = "\n\n… (findings truncated to fit the check output cap)";

fn summary_header(title: &str, context: Option<&str>) -> String {
    match context.filter(|block| !block.is_empty()) {
        Some(block) => format!("{title}\n\n{block}"),
        None => title.to_string(),
    }
}

/// Assemble the complete-PATCH summary in exact bytes: verdict
/// line, coverage/incomplete block, finding blocks, truncation
/// marker when truncated, then the spend footer when present.
/// Findings truncate first (char-boundary walk-back); a footer
/// that cannot fit beside header + marker is dropped whole,
/// never truncated itself, so the verdict line, context block,
/// marker, and footer each survive intact whenever the cap
/// admits them.
fn build_summary(
    title: &str,
    context: Option<&str>,
    finding_lines: &[String],
    footer: Option<&str>,
) -> String {
    let title = clip_bytes(title, CHECK_OUTPUT_MAX_BYTES);
    let marker_reserve = if finding_lines.is_empty() {
        0
    } else {
        TRUNCATION_MARKER.len()
    };
    let context_budget = CHECK_OUTPUT_MAX_BYTES
        .saturating_sub(title.len())
        .saturating_sub(2)
        .saturating_sub(marker_reserve);
    let context = if context_budget == 0 {
        None
    } else {
        context
            .filter(|block| !block.is_empty())
            .map(|block| clip_bytes(block, context_budget))
            .filter(|block| !block.is_empty())
    };
    let header = summary_header(title, context);
    let footer = footer
        .filter(|block| header.len() + 2 + block.len() + marker_reserve <= CHECK_OUTPUT_MAX_BYTES);
    let footer_cost = footer.map_or(0, |block| 2 + block.len());
    let joined = finding_lines.join("\n\n");
    let findings_len = if joined.is_empty() {
        0
    } else {
        2 + joined.len()
    };
    if header.len() + findings_len + footer_cost <= CHECK_OUTPUT_MAX_BYTES {
        let mut out = header;
        if !joined.is_empty() {
            out.push_str("\n\n");
            out.push_str(&joined);
        }
        if let Some(block) = footer {
            out.push_str("\n\n");
            out.push_str(block);
        }
        return out;
    }
    if finding_lines.is_empty() {
        return header;
    }
    let keep_budget = CHECK_OUTPUT_MAX_BYTES
        .saturating_sub(header.len())
        .saturating_sub(2)
        .saturating_sub(footer_cost)
        .saturating_sub(TRUNCATION_MARKER.len());
    let mut keep = keep_budget.min(joined.len());
    while keep > 0 && !joined.is_char_boundary(keep) {
        keep -= 1;
    }
    let mut out = header;
    if keep > 0 {
        out.push_str("\n\n");
        out.push_str(&joined[..keep]);
    }
    out.push_str(TRUNCATION_MARKER);
    if let Some(block) = footer {
        out.push_str("\n\n");
        out.push_str(block);
    }
    out
}

// Intent + persistence primitives

/// Apply `RecordIntent` to the caller-held state clone before the
/// publication claim, so the intent persists atomically inside
/// the claim/terminal save. Callers gate on flag+auth first.
pub(crate) fn apply_record_intent(state: &mut ReviewState, head_sha: &str, generation: u64) {
    let fields = CheckFields::from_review_state(state);
    let (next, _effect) = transition(
        &fields,
        &CheckEvent::RecordIntent {
            head_sha: head_sha.to_string(),
            generation,
        },
        &ConclusionMap::default(),
    );
    next.apply_to(state);
}

#[derive(Debug)]
enum LanePersistError {
    /// Newer generation owns the row (or the row vanished):
    /// abort the pass silently.
    Stale,
    Store(CaduceusError),
}

/// Isolation save: fresh-load the row, generation-check, replace
/// only the nine check fields, save. Publication fields are
/// byte-copied from the loaded row, never recomputed.
fn save_lane_fields(
    store: &ReviewStore,
    repository: &RepositoryId,
    pr: u64,
    expected_generation: u64,
    next: &CheckFields,
) -> Result<(), LanePersistError> {
    let loaded = store
        .review_state(repository, pr)
        .map_err(LanePersistError::Store)?;
    let Some(mut row) = loaded else {
        return Err(LanePersistError::Stale);
    };
    if row.review_generation != expected_generation {
        return Err(LanePersistError::Stale);
    }
    next.apply_to(&mut row);
    match store.save_review_state(&row) {
        Ok(()) => Ok(()),
        Err(CaduceusError::StateCorrupt { .. }) => Err(LanePersistError::Stale),
        Err(err) => Err(LanePersistError::Store(err)),
    }
}

/// Persist or abort: returns false when the pass must stop
/// (stale race logged quietly; store errors warned).
fn persist_or_abort(
    store: &ReviewStore,
    repository: &RepositoryId,
    pr: u64,
    generation: u64,
    next: &CheckFields,
    what: &str,
) -> bool {
    match save_lane_fields(store, repository, pr, generation, next) {
        Ok(()) => true,
        Err(LanePersistError::Stale) => {
            info!(
                target: "caduceus",
                repo = repository.full_name(),
                pr = pr,
                what = what,
                "check lane save lost the generation race; successor owns the row"
            );
            false
        }
        Err(LanePersistError::Store(err)) => {
            warn!(
                target: "caduceus",
                error = %err,
                repo = repository.full_name(),
                pr = pr,
                what = what,
                "check lane save failed; aborting pass (scan retries)"
            );
            false
        }
    }
}

/// FSM `LaneFailure` transition with the caller-stamped error
/// text (truncated to the persistence cap, char-boundary safe).
fn lane_failure_fields(
    fields: &CheckFields,
    class: CheckLaneErrorClass,
    retry_after: Option<chrono::Duration>,
    error_text: &str,
    generation: u64,
    now: DateTime<Utc>,
) -> (CheckFields, CheckEffect) {
    let (mut next, effect) = transition(
        fields,
        &CheckEvent::LaneFailure {
            class,
            retry_after,
            generation,
            now,
        },
        &ConclusionMap::default(),
    );
    next.check_last_error = Some(truncate_error(error_text));
    (next, effect)
}

fn count_failure_effect(ctx: &LaneContext, effect: &CheckEffect) {
    match effect {
        CheckEffect::AbandonLane => ctx.counters.inc_abandoned(),
        CheckEffect::RetryScheduled { .. }
        | CheckEffect::RefreshTokenThenRetry
        | CheckEffect::AdoptOnce => ctx.counters.inc_retried(),
        _ => {}
    }
}

/// Persist a `LaneFailure` disposition and count it. Returns
/// false when the save aborted the pass.
#[allow(clippy::too_many_arguments)]
fn persist_lane_failure(
    store: &ReviewStore,
    repository: &RepositoryId,
    pr: u64,
    fields: &CheckFields,
    class: CheckLaneErrorClass,
    retry_after: Option<std::time::Duration>,
    error_text: &str,
    generation: u64,
    now: DateTime<Utc>,
    ctx: &LaneContext,
) -> (bool, CheckFields, CheckEffect) {
    let retry_after = retry_after.and_then(|d| chrono::Duration::from_std(d).ok());
    let (next, effect) =
        lane_failure_fields(fields, class, retry_after, error_text, generation, now);
    if class == CheckLaneErrorClass::Forbidden {
        ctx.note_forbidden();
    }
    count_failure_effect(ctx, &effect);
    match &effect {
        CheckEffect::AbandonLane => {
            info!(
                target: "caduceus",
                event = EVENT_CHECK_ABANDONED,
                repo = repository.full_name(),
                pr = pr,
                class = ?class,
                "check lane abandoned (sticky unaffected)"
            );
        }
        CheckEffect::RetryScheduled { .. } => {
            info!(
                target: "caduceus",
                event = EVENT_CHECK_RETRY_SCHEDULED,
                repo = repository.full_name(),
                pr = pr,
                class = ?class,
                "check lane retry scheduled"
            );
        }
        _ => {}
    }
    let saved = persist_or_abort(
        store,
        repository,
        pr,
        generation,
        &next,
        "lane failure persist",
    );
    (saved, next, effect)
}

fn client_error_text(err: &CheckClientError) -> String {
    err.to_string()
}

fn own_app_id(cfg: &Config) -> Option<u64> {
    cfg.github_app.as_ref().map(|app| app.app_id)
}

// F4 entry (called from finalize after the sticky terminal save)

/// Run one lane pass for a just-finalized row. Never fails the
/// caller: every outcome is contained (isolation rule). `external` marks
/// gone-state sticky outcomes (PR closed/merged/404).
#[allow(clippy::too_many_arguments)]
pub async fn run_lane_pass_after_sticky(
    client: &Client,
    cfg: &Config,
    store: &ReviewStore,
    repository: &RepositoryId,
    pr: u64,
    head_sha: &str,
    generation: u64,
    seed: &LaneSeed,
    ctx: &LaneContext,
    now: DateTime<Utc>,
    external_invalidation: bool,
) {
    lane_pass_inner(
        client,
        cfg,
        store,
        repository,
        pr,
        head_sha,
        generation,
        seed,
        ctx,
        now,
        external_invalidation,
    )
    .await;
}

// Shared lane pass body (F4 + scan)

#[allow(clippy::too_many_arguments)]
async fn lane_pass_inner(
    client: &Client,
    cfg: &Config,
    store: &ReviewStore,
    repository: &RepositoryId,
    pr: u64,
    head_sha: &str,
    generation: u64,
    seed: &LaneSeed,
    ctx: &LaneContext,
    now: DateTime<Utc>,
    external_invalidation: bool,
) {
    let owner = repository.owner.as_str();
    let repo_name = repository.repo.as_str();
    let map = review_conclusion_map(cfg);

    let loaded = match store.review_state(repository, pr) {
        Ok(Some(row)) => row,
        Ok(None) => return,
        Err(err) => {
            warn!(
                target: "caduceus",
                error = %err,
                repo = repository.full_name(),
                pr = pr,
                "check lane row load failed; aborting pass"
            );
            return;
        }
    };
    if loaded.review_generation != generation {
        return;
    }
    let mut fields = CheckFields::from_review_state(&loaded);
    if let Some(bound) = fields.check_review_generation {
        if bound != generation {
            return;
        }
    }

    // NeverStarted with gates on: record intent defensively
    // (F4 normally persisted it at claim time; the scan only
    // selects intent-bound rows). Gates off: pure no-op so
    // flag-off deployments never grow check fields.
    if fields.check_state == crate::review::CheckState::NeverStarted {
        if !ctx.gates_enabled() {
            return;
        }
        let (next, _effect) = transition(
            &fields,
            &CheckEvent::RecordIntent {
                head_sha: head_sha.to_string(),
                generation,
            },
            &map,
        );
        if !persist_or_abort(store, repository, pr, generation, &next, "intent persist") {
            return;
        }
        fields = next;
    }

    // Gates off (flag/static/broken): queued rows settle locally
    // as Superseded (no HTTP); running rows are left for the
    // startup sweep — the scan never resume-completes them now.
    if !ctx.gates_enabled() {
        if fields.check_state == crate::review::CheckState::Queued {
            let (next, _effect) = transition(
                &fields,
                &CheckEvent::Supersede {
                    successor_head_sha: None,
                    generation,
                },
                &map,
            );
            if persist_or_abort(
                store,
                repository,
                pr,
                generation,
                &next,
                "gate-off supersede",
            ) {
                ctx.counters.inc_superseded();
            }
        }
        return;
    }

    // External invalidation (gone PR): queued settles locally;
    // running is supersede-completed upstream.
    if external_invalidation {
        match fields.check_state {
            crate::review::CheckState::Queued => {
                let (next, _effect) = transition(
                    &fields,
                    &CheckEvent::ExternalInvalidation {
                        reason: crate::review::ExternalReason::ClosedMerged,
                        generation,
                    },
                    &map,
                );
                if persist_or_abort(
                    store,
                    repository,
                    pr,
                    generation,
                    &next,
                    "external supersede",
                ) {
                    ctx.counters.inc_superseded();
                }
            }
            crate::review::CheckState::Running => {
                supersede_running(
                    client, cfg, store, repository, pr, &fields, None, generation, now, ctx,
                )
                .await;
            }
            _ => {}
        }
        return;
    }

    // Per-tick 403 latch: remaining rows skip lane HTTP this tick.
    if ctx.forbidden_this_tick() {
        return;
    }

    // Operator cancel before any create: local terminal only.
    if fields.check_state == crate::review::CheckState::Queued && ctx.cancellation.is_cancelled() {
        let (next, _effect) = transition(&fields, &CheckEvent::OperatorCancel { generation }, &map);
        if persist_or_abort(store, repository, pr, generation, &next, "operator cancel") {
            ctx.counters.inc_superseded();
        }
        return;
    }

    // Fork gate (per row): fail-closed for the lane only. An
    // unproven posture (transient poll failure) defers with retry
    // debt — only a proven fork settles the row locally.
    match poll_pr_head_fork_status(client, owner, repo_name, pr).await {
        PrHeadForkStatus::SameRepo => {}
        PrHeadForkStatus::Unknown => {
            warn!(
                target: "caduceus",
                repo = repository.full_name(),
                pr = pr,
                "check lane deferred: fork posture poll failed (transient); retry scheduled"
            );
            persist_lane_failure(
                store,
                repository,
                pr,
                &fields,
                CheckLaneErrorClass::Retryable,
                None,
                "fork posture poll failed",
                generation,
                now,
                ctx,
            );
            return;
        }
        fork => {
            info!(
                target: "caduceus",
                repo = repository.full_name(),
                pr = pr,
                fork = ?fork,
                "check lane skipped: fork posture forbids create (sticky unaffected)"
            );
            match fields.check_state {
                crate::review::CheckState::Queued => {
                    let (next, _effect) = transition(
                        &fields,
                        &CheckEvent::Supersede {
                            successor_head_sha: None,
                            generation,
                        },
                        &map,
                    );
                    if persist_or_abort(store, repository, pr, generation, &next, "fork supersede")
                    {
                        ctx.counters.inc_superseded();
                    }
                }
                crate::review::CheckState::Running => {
                    supersede_running(
                        client, cfg, store, repository, pr, &fields, None, generation, now, ctx,
                    )
                    .await;
                }
                _ => {}
            }
            return;
        }
    }

    // Predecessor supersede gates any POST for our own head.
    if fields.check_state == crate::review::CheckState::Queued
        && !supersede_predecessor(client, cfg, store, repository, pr, head_sha, generation).await
    {
        return;
    }

    // Ensure-create, then complete.
    if fields.check_state == crate::review::CheckState::Queued {
        match ensure_create_and_bind(
            client, cfg, store, repository, pr, &fields, head_sha, generation, seed, now, ctx,
        )
        .await
        {
            Some((bound, _upstream_started_at)) => fields = bound,
            None => return,
        }
    }

    if fields.check_state == crate::review::CheckState::Running {
        complete_running(
            client, cfg, store, repository, pr, &fields, head_sha, generation, seed, ctx, now,
        )
        .await;
    }
}

/// Supersede-complete a Running row upstream, then persist the
/// FSM Superseded fields on success (or a LaneFailure on error).
#[allow(clippy::too_many_arguments)]
async fn supersede_running(
    client: &Client,
    cfg: &Config,
    store: &ReviewStore,
    repository: &RepositoryId,
    pr: u64,
    fields: &CheckFields,
    successor_head_sha: Option<String>,
    generation: u64,
    now: DateTime<Utc>,
    ctx: &LaneContext,
) {
    let Some(run_id) = fields.check_run_id else {
        return;
    };
    let owner = repository.owner.as_str();
    let repo_name = repository.repo.as_str();
    let map = review_conclusion_map(cfg);
    let (sup_fields, _effect) = transition(
        fields,
        &CheckEvent::Supersede {
            successor_head_sha: successor_head_sha.clone(),
            generation,
        },
        &map,
    );
    let conclusion = map.superseded_running;
    match supersede_complete(
        client,
        cfg,
        owner,
        repo_name,
        run_id,
        successor_head_sha.as_deref(),
        conclusion,
    )
    .await
    {
        Ok(_) => {
            if persist_or_abort(
                store,
                repository,
                pr,
                generation,
                &sup_fields,
                "supersede persist",
            ) {
                ctx.counters.inc_superseded();
                info!(
                    target: "caduceus",
                    event = EVENT_CHECK_SUPERSEDED,
                    repo = repository.full_name(),
                    pr = pr,
                    run_id = run_id,
                    "check run supersede-completed"
                );
            }
        }
        Err(err) => {
            let text = client_error_text(&err);
            persist_lane_failure(
                store,
                repository,
                pr,
                fields,
                err.class(),
                err.retry_after(),
                &text,
                generation,
                now,
                ctx,
            );
        }
    }
}

/// Cap on distinct predecessor heads listed in one supersede pass.
///
/// History retains every force-pushed head, so without a cap
/// GitHub list-call volume grows 1:1 with that count. Heads are
/// newest-first; a pass lists at most this many newest heads,
/// then still creates the successor. Older heads beyond the cap
/// were superseded on earlier ticks.
pub const MAX_PREDECESSOR_HEADS: usize = 32;

/// Predecessor heads for supersession: every distinct head at a
/// history generation below *generation* for this PR, greatest
/// generation first (history retains the head key after the
/// enqueue reset clears state fields). The supersede pass lists
/// at most [`MAX_PREDECESSOR_HEADS`] of these newest heads.
fn predecessor_heads(
    store: &ReviewStore,
    repository: &RepositoryId,
    pr: u64,
    generation: u64,
) -> Vec<String> {
    let Ok(mut rows) = store.history_for_pull_request(repository, pr) else {
        return Vec::new();
    };
    rows.retain(|row| row.review_generation < generation);
    rows.sort_by_key(|row| std::cmp::Reverse(row.review_generation));
    let mut heads: Vec<String> = Vec::new();
    for row in rows {
        if !heads.iter().any(|h| h.eq_ignore_ascii_case(&row.head_sha)) {
            heads.push(row.head_sha);
        }
    }
    heads
}

/// Supersede-complete the newest predecessor heads' live run(s)
/// before our own POST, listing at most [`MAX_PREDECESSOR_HEADS`].
/// Returns false when the pass must abort (any retryable
/// predecessor failure — the scan recomputes and retries;
/// terminal classes log and proceed). A historical head count
/// above the cap does not abort.
#[allow(clippy::too_many_arguments)]
async fn supersede_predecessor(
    client: &Client,
    cfg: &Config,
    store: &ReviewStore,
    repository: &RepositoryId,
    pr: u64,
    own_head_sha: &str,
    generation: u64,
) -> bool {
    let owner = repository.owner.as_str();
    let repo_name = repository.repo.as_str();
    let conclusion = review_conclusion_map(cfg).superseded_running;
    let app_id = own_app_id(cfg);
    let proceed_on = |class: CheckLaneErrorClass| {
        matches!(
            class,
            CheckLaneErrorClass::Forbidden
                | CheckLaneErrorClass::Validation
                | CheckLaneErrorClass::NotFound
        )
    };
    let mut heads = predecessor_heads(store, repository, pr, generation);
    heads.retain(|pred_head| !pred_head.eq_ignore_ascii_case(own_head_sha));
    if heads.len() > MAX_PREDECESSOR_HEADS {
        warn!(
            target: "caduceus",
            repo = repository.full_name(),
            pr = pr,
            cap = MAX_PREDECESSOR_HEADS,
            heads = heads.len(),
            "predecessor head count exceeds cap; truncating to newest heads"
        );
        heads.truncate(MAX_PREDECESSOR_HEADS);
    }
    for pred_head in heads {
        let proceed = match list_adopt(client, owner, repo_name, &pred_head, app_id).await {
            Ok(AdoptOutcome::Absent) => true,
            Ok(AdoptOutcome::Adopted(detail)) => match detail.require_id() {
                Ok(run_id) => {
                    match supersede_complete(
                        client,
                        cfg,
                        owner,
                        repo_name,
                        run_id,
                        Some(own_head_sha),
                        conclusion,
                    )
                    .await
                    {
                        Ok(_) => true,
                        Err(err) => {
                            let class = err.class();
                            if proceed_on(class) {
                                warn!(
                                    target: "caduceus",
                                    error = %err,
                                    repo = repository.full_name(),
                                    pr = pr,
                                    run_id = run_id,
                                    class = ?class,
                                    "predecessor supersede failed terminally; proceeding to successor create"
                                );
                                true
                            } else {
                                warn!(
                                    target: "caduceus",
                                    error = %err,
                                    repo = repository.full_name(),
                                    pr = pr,
                                    run_id = run_id,
                                    class = ?class,
                                    "predecessor supersede failed retryably; aborting pass before successor create"
                                );
                                false
                            }
                        }
                    }
                }
                Err(err) => {
                    warn!(
                        target: "caduceus",
                        error = %err,
                        repo = repository.full_name(),
                        pr = pr,
                        "predecessor adopt detail malformed; proceeding"
                    );
                    true
                }
            },
            Ok(AdoptOutcome::Ambiguous(rows)) => {
                let mut ambiguous_proceed = true;
                for detail in &rows {
                    if let Ok(run_id) = detail.require_id() {
                        match supersede_complete(
                            client,
                            cfg,
                            owner,
                            repo_name,
                            run_id,
                            Some(own_head_sha),
                            conclusion,
                        )
                        .await
                        {
                            Ok(_) => {}
                            Err(err) => {
                                let class = err.class();
                                log_predecessor_ambiguous_failure(
                                    repository, pr, run_id, class, &err,
                                );
                                if !proceed_on(class) {
                                    ambiguous_proceed = false;
                                    break;
                                }
                            }
                        }
                    }
                }
                ambiguous_proceed
            }
            Err(err) => {
                let class = err.class();
                if proceed_on(class) {
                    warn!(
                        target: "caduceus",
                        error = %err,
                        repo = repository.full_name(),
                        pr = pr,
                        class = ?class,
                        "predecessor adopt failed terminally; proceeding to successor create"
                    );
                    true
                } else {
                    warn!(
                        target: "caduceus",
                        error = %err,
                        repo = repository.full_name(),
                        pr = pr,
                        class = ?class,
                        "predecessor adopt failed retryably; aborting pass"
                    );
                    false
                }
            }
        };
        if !proceed {
            return false;
        }
    }
    true
}

fn log_predecessor_ambiguous_failure(
    repository: &RepositoryId,
    pr: u64,
    run_id: u64,
    class: CheckLaneErrorClass,
    err: &CheckClientError,
) {
    warn!(
        target: "caduceus",
        error = %err,
        repo = repository.full_name(),
        pr = pr,
        run_id = run_id,
        class = ?class,
        "predecessor ambiguous-row supersede failed"
    );
}

/// Bind a created/adopted run id onto Queued fields and persist
/// (PersistThenPublish). Returns the Running fields, or None to
/// abort the pass (unexpected FSM effect or persist loss).
#[allow(clippy::too_many_arguments)]
fn bind_create(
    store: &ReviewStore,
    repository: &RepositoryId,
    pr: u64,
    fields: &CheckFields,
    run_id: u64,
    adopted: bool,
    head_sha: &str,
    generation: u64,
    ctx: &LaneContext,
) -> Option<CheckFields> {
    let event = if adopted {
        CheckEvent::Adopted {
            run_id,
            head_sha: head_sha.to_string(),
            generation,
        }
    } else {
        CheckEvent::Created {
            run_id,
            head_sha: head_sha.to_string(),
            generation,
        }
    };
    let (next, effect) = transition(fields, &event, &ConclusionMap::default());
    if effect != CheckEffect::PersistThenPublish {
        warn!(
            target: "caduceus",
            repo = repository.full_name(),
            pr = pr,
            run_id = run_id,
            adopted = adopted,
            "check bind transition not PersistThenPublish; aborting pass"
        );
        return None;
    }
    if !persist_or_abort(store, repository, pr, generation, &next, "create persist") {
        return None;
    }
    ctx.counters.inc_created();
    info!(
        target: "caduceus",
        event = EVENT_CHECK_CREATED,
        repo = repository.full_name(),
        pr = pr,
        run_id = run_id,
        adopted = adopted,
        "check run bound"
    );
    Some(next)
}

/// Ensure-create for a Queued row: adopt-first via the client,
/// POST only on proven absence, Ambiguous cleanup (supersede all
/// but newest, then one re-adopt), Unauthorized refresh-retry
/// once (re-adopt + retry; the transport owns token refresh — no
/// public invalidation seam exists on `Client`).
#[allow(clippy::too_many_arguments)]
async fn ensure_create_and_bind(
    client: &Client,
    cfg: &Config,
    store: &ReviewStore,
    repository: &RepositoryId,
    pr: u64,
    fields: &CheckFields,
    head_sha: &str,
    generation: u64,
    seed: &LaneSeed,
    now: DateTime<Utc>,
    ctx: &LaneContext,
) -> Option<(CheckFields, Option<DateTime<Utc>>)> {
    let owner = repository.owner.as_str();
    let repo_name = repository.repo.as_str();
    let create_started_at =
        CheckRunTimestamps::sanitize(seed.started_at, seed.finished_at, now).started_at;
    match create_or_adopt(
        client,
        owner,
        repo_name,
        head_sha,
        own_app_id(cfg),
        create_started_at,
    )
    .await
    {
        Ok(CreateOutcome::Created(detail)) => match detail.require_id() {
            Ok(run_id) => bind_create(
                store, repository, pr, fields, run_id, false, head_sha, generation, ctx,
            )
            .map(|bound| (bound, detail.started_at)),
            Err(_) => None,
        },
        Ok(CreateOutcome::Adopted(detail)) => bind_from_detail(
            store, repository, pr, fields, &detail, head_sha, generation, ctx,
        )
        .map(|bound| (bound, detail.started_at)),
        Err(CheckClientError::Ambiguous(rows)) => {
            // Supersede every candidate except the newest (rows
            // arrive id-ascending), then re-adopt once.
            let extras: &[crate::github::check_run::CheckRunDetail] = match rows.split_last() {
                Some((_newest, extras)) => extras,
                None => return None,
            };
            let conclusion = review_conclusion_map(cfg).superseded_running;
            for extra in extras {
                let Ok(run_id) = extra.require_id() else {
                    continue;
                };
                match supersede_complete(
                    client,
                    cfg,
                    owner,
                    repo_name,
                    run_id,
                    Some(head_sha),
                    conclusion,
                )
                .await
                {
                    Ok(_) => {}
                    Err(err) => {
                        let class = err.class();
                        if matches!(
                            class,
                            CheckLaneErrorClass::Retryable
                                | CheckLaneErrorClass::Transport
                                | CheckLaneErrorClass::Unauthorized
                        ) {
                            warn!(
                                target: "caduceus",
                                error = %err,
                                repo = repository.full_name(),
                                pr = pr,
                                run_id = run_id,
                                class = ?class,
                                "ambiguous cleanup supersede failed retryably; aborting pass"
                            );
                            return None;
                        }
                        warn!(
                            target: "caduceus",
                            error = %err,
                            repo = repository.full_name(),
                            pr = pr,
                            run_id = run_id,
                            class = ?class,
                            "ambiguous cleanup supersede failed terminally; continuing cleanup"
                        );
                    }
                }
            }
            match create_or_adopt(
                client,
                owner,
                repo_name,
                head_sha,
                own_app_id(cfg),
                create_started_at,
            )
            .await
            {
                Ok(detail) => bind_from_outcome(
                    store, repository, pr, fields, detail, head_sha, generation, ctx,
                ),
                Err(err) => {
                    let text = client_error_text(&err);
                    persist_lane_failure(
                        store,
                        repository,
                        pr,
                        fields,
                        err.class(),
                        err.retry_after(),
                        &text,
                        generation,
                        now,
                        ctx,
                    );
                    None
                }
            }
        }
        Err(err) if err.class() == CheckLaneErrorClass::Unauthorized => {
            // Refresh execution: persist the FSM refresh arm,
            // then re-adopt + retry the create once same-pass.
            let text = client_error_text(&err);
            let (saved, f1, _effect) = persist_lane_failure(
                store,
                repository,
                pr,
                fields,
                CheckLaneErrorClass::Unauthorized,
                None,
                &text,
                generation,
                now,
                ctx,
            );
            if !saved {
                return None;
            }
            match create_or_adopt(
                client,
                owner,
                repo_name,
                head_sha,
                own_app_id(cfg),
                create_started_at,
            )
            .await
            {
                Ok(outcome) => bind_from_outcome(
                    store, repository, pr, &f1, outcome, head_sha, generation, ctx,
                ),
                Err(err2) => {
                    let text2 = client_error_text(&err2);
                    persist_lane_failure(
                        store,
                        repository,
                        pr,
                        &f1,
                        err2.class(),
                        err2.retry_after(),
                        &text2,
                        generation,
                        now,
                        ctx,
                    );
                    None
                }
            }
        }
        Err(err) => {
            let text = client_error_text(&err);
            persist_lane_failure(
                store,
                repository,
                pr,
                fields,
                err.class(),
                err.retry_after(),
                &text,
                generation,
                now,
                ctx,
            );
            None
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn bind_from_detail(
    store: &ReviewStore,
    repository: &RepositoryId,
    pr: u64,
    fields: &CheckFields,
    detail: &crate::github::check_run::CheckRunDetail,
    head_sha: &str,
    generation: u64,
    ctx: &LaneContext,
) -> Option<CheckFields> {
    match detail.require_id() {
        Ok(run_id) => bind_create(
            store, repository, pr, fields, run_id, true, head_sha, generation, ctx,
        ),
        Err(_) => {
            warn!(
                target: "caduceus",
                repo = repository.full_name(),
                pr = pr,
                "adopted/created check detail missing id; aborting pass"
            );
            None
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn bind_from_outcome(
    store: &ReviewStore,
    repository: &RepositoryId,
    pr: u64,
    fields: &CheckFields,
    outcome: CreateOutcome,
    head_sha: &str,
    generation: u64,
    ctx: &LaneContext,
) -> Option<(CheckFields, Option<DateTime<Utc>>)> {
    match outcome {
        CreateOutcome::Created(detail) => match detail.require_id() {
            Ok(run_id) => bind_create(
                store, repository, pr, fields, run_id, false, head_sha, generation, ctx,
            )
            .map(|bound| (bound, detail.started_at)),
            Err(_) => None,
        },
        CreateOutcome::Adopted(detail) => bind_from_detail(
            store, repository, pr, fields, &detail, head_sha, generation, ctx,
        )
        .map(|bound| (bound, detail.started_at)),
    }
}

// Complete step (Running with a bound run id)

/// Deadline predicate: the run deadline is
/// dispatch + `run_timeout_seconds`; `started_at` + timeout
/// reconstructs it at finalize. `started_at: None` (migrated)
/// never exceeds.
fn deadline_exceeded(seed: &LaneSeed, cfg: &Config, now: DateTime<Utc>) -> bool {
    seed.started_at
        .is_some_and(|t| now > t + chrono::Duration::seconds(cfg.run_timeout_seconds as i64))
}

/// Emit the lane-complete PATCH. Returns Ok(true) when the run
/// completed upstream (caller persists the Completed fields).
#[allow(clippy::too_many_arguments)]
async fn patch_complete(
    client: &Client,
    cfg: &Config,
    repository: &RepositoryId,
    run_id: u64,
    conclusion: CheckConclusion,
    title: &str,
    seed: &LaneSeed,
    timestamps: CheckRunTimestamps,
) -> Result<(), CheckClientError> {
    let output = CheckRunOutput {
        title: title.to_string(),
        summary: build_summary(
            title,
            seed.context_block.as_deref(),
            &seed.finding_lines,
            seed.spend_footer.as_deref(),
        ),
        text: None,
    };
    complete_check_run(
        client,
        cfg,
        repository.owner.as_str(),
        repository.repo.as_str(),
        run_id,
        conclusion,
        &output,
        timestamps,
    )
    .await
    .map(|_| ())
}

/// Shared PATCH-error disposition for complete attempts:
/// Validation (incl. server 422) falls back to a supersede-
/// complete of the zombie (findings-free template) before any
/// LaneFailure; Unauthorized persists the refresh arm and retries
/// the PATCH once; everything else persists LaneFailure.
#[allow(clippy::too_many_arguments)]
async fn handle_complete_patch_error(
    client: &Client,
    cfg: &Config,
    store: &ReviewStore,
    repository: &RepositoryId,
    pr: u64,
    fields_before: &CheckFields,
    run_id: u64,
    conclusion: CheckConclusion,
    title: &str,
    err: CheckClientError,
    generation: u64,
    seed: &LaneSeed,
    timestamps: CheckRunTimestamps,
    now: DateTime<Utc>,
    ctx: &LaneContext,
) {
    let map = review_conclusion_map(cfg);
    match err.class() {
        CheckLaneErrorClass::Validation => {
            // Zombie recovery: a rejected
            // complete leaves the run in_progress; supersede-
            // complete it with the small fixed template now.
            match supersede_complete(
                client,
                cfg,
                repository.owner.as_str(),
                repository.repo.as_str(),
                run_id,
                None,
                map.superseded_running,
            )
            .await
            {
                Ok(_) => {
                    let (sup_fields, _effect) = transition(
                        fields_before,
                        &CheckEvent::Supersede {
                            successor_head_sha: None,
                            generation,
                        },
                        &map,
                    );
                    if persist_or_abort(
                        store,
                        repository,
                        pr,
                        generation,
                        &sup_fields,
                        "zombie supersede persist",
                    ) {
                        ctx.counters.inc_superseded();
                        info!(
                            target: "caduceus",
                            event = EVENT_CHECK_SUPERSEDED,
                            repo = repository.full_name(),
                            pr = pr,
                            run_id = run_id,
                            "rejected complete supersede-completed the zombie"
                        );
                    }
                }
                Err(fb) => {
                    let text = client_error_text(&fb);
                    persist_lane_failure(
                        store,
                        repository,
                        pr,
                        fields_before,
                        fb.class(),
                        fb.retry_after(),
                        &text,
                        generation,
                        now,
                        ctx,
                    );
                }
            }
        }
        CheckLaneErrorClass::Unauthorized => {
            let text = client_error_text(&err);
            let (saved, f1, _effect) = persist_lane_failure(
                store,
                repository,
                pr,
                fields_before,
                CheckLaneErrorClass::Unauthorized,
                None,
                &text,
                generation,
                now,
                ctx,
            );
            if !saved {
                return;
            }
            // One retry same-pass (transport refresh already
            // consumed its internal 401 replay; re-PATCH is the
            // lane-level refresh execution; the re-adopt rule does
            // not apply to a bound-id PATCH).
            match patch_complete(
                client, cfg, repository, run_id, conclusion, title, seed, timestamps,
            )
            .await
            {
                Ok(()) => {
                    let (next, _effect) = complete_transition(&f1, seed, generation, now, &map);
                    if persist_or_abort(
                        store,
                        repository,
                        pr,
                        generation,
                        &next,
                        "complete persist after refresh retry",
                    ) {
                        ctx.counters.inc_completed();
                    }
                }
                Err(err2) => {
                    let text2 = client_error_text(&err2);
                    persist_lane_failure(
                        store,
                        repository,
                        pr,
                        &f1,
                        err2.class(),
                        err2.retry_after(),
                        &text2,
                        generation,
                        now,
                        ctx,
                    );
                }
            }
        }
        _ => {
            let text = client_error_text(&err);
            persist_lane_failure(
                store,
                repository,
                pr,
                fields_before,
                err.class(),
                err.retry_after(),
                &text,
                generation,
                now,
                ctx,
            );
        }
    }
}

/// FSM Complete transition for the seed outcome (pure; the
/// caller PATCHes first, then persists these fields).
fn complete_transition(
    fields: &CheckFields,
    seed: &LaneSeed,
    generation: u64,
    now: DateTime<Utc>,
    map: &ConclusionMap,
) -> (CheckFields, CheckEffect) {
    transition(
        fields,
        &CheckEvent::Complete {
            outcome: seed.outcome(),
            has_fail: seed.has_fail(),
            generation,
            now,
        },
        map,
    )
}

/// Complete a Running row: deadline → cancel → GET readback →
/// PATCH. GET-first matters only for the
/// crash-after-PATCH window (completed+matching needs no PATCH);
/// a re-PATCH of an already-completed run settles as 200, so a
/// mismatch PATCH
/// is always safe.
#[allow(clippy::too_many_arguments)]
async fn complete_running(
    client: &Client,
    cfg: &Config,
    store: &ReviewStore,
    repository: &RepositoryId,
    pr: u64,
    fields: &CheckFields,
    head_sha: &str,
    generation: u64,
    seed: &LaneSeed,
    ctx: &LaneContext,
    now: DateTime<Utc>,
) {
    let Some(run_id) = fields.check_run_id else {
        return;
    };
    let map = review_conclusion_map(cfg);

    // 1. Deadline overrides every outcome; upstream started_at is
    // unread here, so omit timestamps rather than risking a 422.
    if deadline_exceeded(seed, cfg, now) {
        let (next, effect) = transition(
            fields,
            &CheckEvent::DeadlineExceeded { generation, now },
            &map,
        );
        let (conclusion, title) = match effect {
            CheckEffect::CompletePatch { conclusion, title } => (conclusion, title),
            _ => (CheckConclusion::TimedOut, "Timed out".to_string()),
        };
        let timestamps = CheckRunTimestamps::default();
        match patch_complete(
            client, cfg, repository, run_id, conclusion, &title, seed, timestamps,
        )
        .await
        {
            Ok(()) => {
                if persist_or_abort(store, repository, pr, generation, &next, "deadline persist") {
                    ctx.counters.inc_completed();
                }
            }
            Err(err) => {
                handle_complete_patch_error(
                    client, cfg, store, repository, pr, fields, run_id, conclusion, &title, err,
                    generation, seed, timestamps, now, ctx,
                )
                .await;
            }
        }
        return;
    }

    // 2. Operator cancel observed between create and complete; omit
    // timestamps because upstream started_at has not been read back.
    if ctx.cancellation.is_cancelled() {
        let (next, effect) = transition(fields, &CheckEvent::OperatorCancel { generation }, &map);
        let (conclusion, title) = match effect {
            CheckEffect::CompletePatch { conclusion, title } => (conclusion, title),
            _ => (CheckConclusion::Cancelled, "Cancelled".to_string()),
        };
        let timestamps = CheckRunTimestamps::default();
        match patch_complete(
            client, cfg, repository, run_id, conclusion, &title, seed, timestamps,
        )
        .await
        {
            Ok(()) => {
                if persist_or_abort(store, repository, pr, generation, &next, "cancel persist") {
                    ctx.counters.inc_completed();
                }
            }
            Err(err) => {
                handle_complete_patch_error(
                    client, cfg, store, repository, pr, fields, run_id, conclusion, &title, err,
                    generation, seed, timestamps, now, ctx,
                )
                .await;
            }
        }
        return;
    }

    // 3. GET readback (one Unauthorized retry, then LaneFailure).
    let detail = match get_check_run_with_retry(
        client, cfg, store, repository, pr, fields, run_id, generation, now, ctx,
    )
    .await
    {
        Some(detail) => detail,
        None => return,
    };
    let (complete_fields, effect) = complete_transition(fields, seed, generation, now, &map);
    let (conclusion, title) = match &effect {
        CheckEffect::CompletePatch { conclusion, title } => (*conclusion, title.clone()),
        // Queued/terminal shapes never reach here (Running with
        // run_id); defensive no-op.
        _ => return,
    };
    match detail {
        Some(detail) if detail.status.as_deref() == Some("completed") => {
            let upstream = detail.conclusion.as_deref().unwrap_or("");
            if upstream == conclusion.wire() {
                // Crash-after-PATCH window: already completed as
                // derived — persist locally, send nothing.
                if persist_or_abort(
                    store,
                    repository,
                    pr,
                    generation,
                    &complete_fields,
                    "readback-complete persist",
                ) {
                    ctx.counters.inc_completed();
                }
                return;
            }
            let timestamps = CheckRunTimestamps::sanitize(seed.started_at, seed.finished_at, now)
                .for_existing_start(detail.started_at);
            patch_derived(
                client,
                cfg,
                store,
                repository,
                pr,
                fields,
                &complete_fields,
                run_id,
                conclusion,
                &title,
                generation,
                seed,
                timestamps,
                now,
                ctx,
            )
            .await;
        }
        Some(detail) => {
            let timestamps = CheckRunTimestamps::sanitize(seed.started_at, seed.finished_at, now)
                .for_existing_start(detail.started_at);
            patch_derived(
                client,
                cfg,
                store,
                repository,
                pr,
                fields,
                &complete_fields,
                run_id,
                conclusion,
                &title,
                generation,
                seed,
                timestamps,
                now,
                ctx,
            )
            .await;
        }
        None => {
            // By-id 404: the run is gone upstream — adopt cycle.
            adopt_recovery(
                client, cfg, store, repository, pr, fields, head_sha, generation, seed, now, ctx,
            )
            .await;
        }
    }
}

/// GET by id with the Unauthorized refresh-retry-once execution.
/// `None` in the return means the pass already persisted a
/// failure (or aborted) — inner `Option` preserves the client's
/// 404-as-`Ok(None)` distinction for the caller.
#[allow(clippy::too_many_arguments)]
async fn get_check_run_with_retry(
    client: &Client,
    _cfg: &Config,
    store: &ReviewStore,
    repository: &RepositoryId,
    pr: u64,
    fields: &CheckFields,
    run_id: u64,
    generation: u64,
    now: DateTime<Utc>,
    ctx: &LaneContext,
) -> Option<Option<crate::github::check_run::CheckRunDetail>> {
    let owner = repository.owner.as_str();
    let repo_name = repository.repo.as_str();
    match get_check_run(client, owner, repo_name, run_id).await {
        Ok(detail) => Some(detail),
        Err(err) if err.class() == CheckLaneErrorClass::Unauthorized => {
            let text = client_error_text(&err);
            let (saved, f1, _effect) = persist_lane_failure(
                store,
                repository,
                pr,
                fields,
                CheckLaneErrorClass::Unauthorized,
                None,
                &text,
                generation,
                now,
                ctx,
            );
            if !saved {
                return None;
            }
            match get_check_run(client, owner, repo_name, run_id).await {
                Ok(detail) => Some(detail),
                Err(err2) => {
                    let text2 = client_error_text(&err2);
                    persist_lane_failure(
                        store,
                        repository,
                        pr,
                        &f1,
                        err2.class(),
                        err2.retry_after(),
                        &text2,
                        generation,
                        now,
                        ctx,
                    );
                    None
                }
            }
        }
        Err(err) => {
            let text = client_error_text(&err);
            persist_lane_failure(
                store,
                repository,
                pr,
                fields,
                err.class(),
                err.retry_after(),
                &text,
                generation,
                now,
                ctx,
            );
            None
        }
    }
}

/// PATCH the derived completion; persist Completed on 2xx.
#[allow(clippy::too_many_arguments)]
async fn patch_derived(
    client: &Client,
    cfg: &Config,
    store: &ReviewStore,
    repository: &RepositoryId,
    pr: u64,
    fields_before: &CheckFields,
    complete_fields: &CheckFields,
    run_id: u64,
    conclusion: CheckConclusion,
    title: &str,
    generation: u64,
    seed: &LaneSeed,
    timestamps: CheckRunTimestamps,
    now: DateTime<Utc>,
    ctx: &LaneContext,
) {
    match patch_complete(
        client, cfg, repository, run_id, conclusion, title, seed, timestamps,
    )
    .await
    {
        Ok(()) => {
            if persist_or_abort(
                store,
                repository,
                pr,
                generation,
                complete_fields,
                "complete persist",
            ) {
                ctx.counters.inc_completed();
                info!(
                    target: "caduceus",
                    event = EVENT_CHECK_COMPLETED,
                    repo = repository.full_name(),
                    pr = pr,
                    run_id = run_id,
                    conclusion = conclusion.wire(),
                    "check run completed"
                );
            }
        }
        Err(err) => {
            handle_complete_patch_error(
                client,
                cfg,
                store,
                repository,
                pr,
                fields_before,
                run_id,
                conclusion,
                title,
                err,
                generation,
                seed,
                timestamps,
                now,
                ctx,
            )
            .await;
        }
    }
}

/// By-id 404 recovery: stamp NotFound (AdoptOnce), adopt
/// the replacement run if one exists (rebind + PATCH same pass),
/// else AdoptMissed → Queued → recreate once same pass. The FSM
/// budget converges repeats to Abandoned across passes.
#[allow(clippy::too_many_arguments)]
async fn adopt_recovery(
    client: &Client,
    cfg: &Config,
    store: &ReviewStore,
    repository: &RepositoryId,
    pr: u64,
    fields: &CheckFields,
    head_sha: &str,
    generation: u64,
    seed: &LaneSeed,
    now: DateTime<Utc>,
    ctx: &LaneContext,
) {
    // Second consecutive 404 cycle (entry already stamped
    // NotFound by a prior pass): the recreate budget resets on
    // bind, so convergence keys on the retained class marker —
    // AdoptMissed from Queued abandons.
    let second_cycle = fields.check_last_error_class == Some(CheckLaneErrorClass::NotFound);
    let (saved, f1, effect) = persist_lane_failure(
        store,
        repository,
        pr,
        fields,
        CheckLaneErrorClass::NotFound,
        None,
        "check run not found on readback",
        generation,
        now,
        ctx,
    );
    if !saved || effect == CheckEffect::AbandonLane {
        return;
    }
    let owner = repository.owner.as_str();
    let repo_name = repository.repo.as_str();
    let map = review_conclusion_map(cfg);
    let adopted = match list_adopt(client, owner, repo_name, head_sha, own_app_id(cfg)).await {
        Ok(AdoptOutcome::Adopted(detail)) => {
            detail.require_id().ok().map(|id| (id, detail.started_at))
        }
        Ok(AdoptOutcome::Ambiguous(rows)) => {
            // Bind the newest; supersede the extras first.
            let conclusion = map.superseded_running;
            match rows.split_last() {
                Some((newest, extras)) => {
                    for extra in extras {
                        if let Ok(extra_id) = extra.require_id() {
                            let _ = supersede_complete(
                                client,
                                cfg,
                                owner,
                                repo_name,
                                extra_id,
                                Some(head_sha),
                                conclusion,
                            )
                            .await;
                        }
                    }
                    newest.require_id().ok().map(|id| (id, newest.started_at))
                }
                None => None,
            }
        }
        Ok(AdoptOutcome::Absent) => None,
        Err(err) => {
            let text = client_error_text(&err);
            persist_lane_failure(
                store,
                repository,
                pr,
                &f1,
                err.class(),
                err.retry_after(),
                &text,
                generation,
                now,
                ctx,
            );
            return;
        }
    };
    if let Some((new_run_id, existing_started_at)) = adopted {
        // Direct rebind (no FSM rebind event exists): state
        // stays Running, run id replaced, budget continuity kept.
        let mut rebound = f1.clone();
        rebound.check_run_id = Some(new_run_id);
        rebound.check_last_error = None;
        rebound.check_last_error_class = None;
        if !persist_or_abort(
            store,
            repository,
            pr,
            generation,
            &rebound,
            "adopt rebind persist",
        ) {
            return;
        }
        let (complete_fields, effect) = complete_transition(&rebound, seed, generation, now, &map);
        let (conclusion, title) = match &effect {
            CheckEffect::CompletePatch { conclusion, title } => (*conclusion, title.clone()),
            _ => return,
        };
        let timestamps = CheckRunTimestamps::sanitize(seed.started_at, seed.finished_at, now)
            .for_existing_start(existing_started_at);
        patch_derived(
            client,
            cfg,
            store,
            repository,
            pr,
            &rebound,
            &complete_fields,
            new_run_id,
            conclusion,
            &title,
            generation,
            seed,
            timestamps,
            now,
            ctx,
        )
        .await;
        return;
    }
    // AdoptMissed: Running -> Queued (class retained as marker).
    let (f2, _effect) = transition(&f1, &CheckEvent::AdoptMissed { generation }, &map);
    if !persist_or_abort(
        store,
        repository,
        pr,
        generation,
        &f2,
        "adopt-missed persist",
    ) {
        return;
    }
    if second_cycle {
        let (f3, eff3) = transition(&f2, &CheckEvent::AdoptMissed { generation }, &map);
        if persist_or_abort(
            store,
            repository,
            pr,
            generation,
            &f3,
            "adopt-missed abandon persist",
        ) {
            count_failure_effect(ctx, &eff3);
        }
        return;
    }
    // Recreate once (absence just proven by the adopt above).
    if let Some((bound, upstream_started_at)) = ensure_create_and_bind(
        client, cfg, store, repository, pr, &f2, head_sha, generation, seed, now, ctx,
    )
    .await
    {
        let (complete_fields, effect) = complete_transition(&bound, seed, generation, now, &map);
        let (conclusion, title) = match &effect {
            CheckEffect::CompletePatch { conclusion, title } => (*conclusion, title.clone()),
            _ => return,
        };
        if let Some(new_run_id) = bound.check_run_id {
            let timestamps = CheckRunTimestamps::sanitize(seed.started_at, seed.finished_at, now)
                .for_existing_start(upstream_started_at);
            patch_derived(
                client,
                cfg,
                store,
                repository,
                pr,
                &bound,
                &complete_fields,
                new_run_id,
                conclusion,
                &title,
                generation,
                seed,
                timestamps,
                now,
                ctx,
            )
            .await;
        }
    }
}

// Cross-tick scan (crash windows F4 did not finish)

/// Build the lane seed from the persisted history blob for one
/// due head (scan twin of the finalize-time derivation).
/// `Ok(None)` = no history row (caller applies the gone-state
/// disposition). Parse refusals are `Err` (log + skip: sticky
/// owns the retryable path and malformed rows never enter lane).
fn build_seed_from_history(
    cfg: &Config,
    store: &ReviewStore,
    repository: &RepositoryId,
    pr: u64,
    head_sha: &str,
    _generation: u64,
) -> Result<Option<LaneSeed>, CaduceusError> {
    let rows = store.history_for_head_sha(repository, pr, head_sha)?;
    let Some(row) = rows.last() else {
        return Ok(None);
    };
    let parsed = parse_review_result_any(&row.result_json)?;
    Ok(Some(match &parsed.review {
        Some(review) => LaneSeed {
            derived: Some(derive_check_outcome(
                parsed.status,
                Some(review),
                &parsed.meta,
            )),
            started_at: parsed.meta.started_at,
            finished_at: parsed.meta.finished_at,
            finding_lines: render_finding_lines(review),
            spend_footer: seed_spend_footer(&parsed.meta, crate::infra::config::show_spend(cfg)),
            context_block: seed_check_context(review, &parsed.meta),
        },
        None => LaneSeed::execution_error(parsed.meta.started_at, parsed.meta.finished_at),
    }))
}

/// Run the lane scan over every due row (Queued/Running with
/// intent bound, plus Validation-abandoned zombie recovery).
/// Returns the number of entries attempted. Never fails the
/// tick: store/query errors log and yield 0.
pub async fn run_due_check_lane_pass(
    client: &Client,
    cfg: &Config,
    store: &ReviewStore,
    now: DateTime<Utc>,
    ctx: &LaneContext,
) -> u32 {
    let due = match store.due_check_publications(now) {
        Ok(due) => due,
        Err(err) => {
            warn!(
                target: "caduceus",
                error = %err,
                "check lane due scan failed; skipping this tick"
            );
            return 0;
        }
    };
    let mut attempted = 0u32;
    for entry in &due {
        attempted += 1;
        if entry.zombie_recovery {
            // Lane gate off (flag/static/broken): no zombie HTTP
            // either — `checks_enabled: false` stays sticky-only;
            // the startup sweep owns flag-off supersession.
            if ctx.gates_enabled() {
                recover_zombie(client, cfg, store, entry, ctx, now).await;
            }
            continue;
        }
        let (seed, external) = match build_seed_from_history(
            cfg,
            store,
            &entry.repository,
            entry.pull_request,
            &entry.head_sha,
            entry.generation,
        ) {
            Ok(Some(seed)) => (seed, false),
            // Missing history row: gone-state disposition.
            Ok(None) => (LaneSeed::execution_error(None, None), true),
            Err(err) => {
                warn!(
                    target: "caduceus",
                    error = %err,
                    repo = entry.repository.full_name(),
                    pr = entry.pull_request,
                    "check lane seed derivation failed; skipping row"
                );
                continue;
            }
        };
        lane_pass_inner(
            client,
            cfg,
            store,
            &entry.repository,
            entry.pull_request,
            &entry.head_sha,
            entry.generation,
            &seed,
            ctx,
            now,
            external,
        )
        .await;
    }
    attempted
}

/// Persist a zombie-recovery fields edit with the generation
/// guard (mirrors [`sweep_save`]). Returns true on save.
fn zombie_persist(
    store: &ReviewStore,
    entry: &DueCheckPublication,
    edit: impl FnOnce(&mut CheckFields),
) -> bool {
    let loaded = match store.review_state(&entry.repository, entry.pull_request) {
        Ok(Some(row)) => row,
        _ => return false,
    };
    if loaded.review_generation != entry.generation {
        return false;
    }
    let mut fields = CheckFields::from_review_state(&loaded);
    edit(&mut fields);
    persist_or_abort(
        store,
        &entry.repository,
        entry.pull_request,
        entry.generation,
        &fields,
        "zombie persist",
    )
}

/// Zombie recovery for Validation-abandoned rows (rejected
/// completes whose supersede fallback also failed): GET the run;
/// still live upstream → one supersede-complete attempt. The
/// local row stays Abandoned (diagnostics preserved), but a
/// converged row (upstream completed/gone, or supersede landed)
/// clears its error class + run id so the due scan stops
/// selecting it; failures persist retry debt instead of
/// re-polling every tick. Never consumes FSM budget.
#[allow(clippy::too_many_arguments)]
async fn recover_zombie(
    client: &Client,
    cfg: &Config,
    store: &ReviewStore,
    entry: &DueCheckPublication,
    ctx: &LaneContext,
    now: DateTime<Utc>,
) {
    let Some(run_id) = entry.check_run_id else {
        return;
    };
    let owner = entry.repository.owner.as_str();
    let repo_name = entry.repository.repo.as_str();
    // Convergence: upstream run is finished (or gone) — clear the
    // recovery binding locally so the row leaves the due set.
    let converge = |store: &ReviewStore| {
        zombie_persist(store, entry, |f| {
            f.check_last_error_class = None;
            f.check_run_id = None;
            f.check_next_attempt_at = None;
        });
    };
    // Deferral: retry debt spaces re-polls (due arm honors it).
    let defer = |store: &ReviewStore| {
        zombie_persist(store, entry, |f| {
            f.check_next_attempt_at = Some(now + chrono::Duration::seconds(300));
        });
    };
    match get_check_run(client, owner, repo_name, run_id).await {
        Ok(Some(detail)) if detail.status.as_deref() != Some("completed") => {
            let conclusion = review_conclusion_map(cfg).superseded_running;
            match supersede_complete(client, cfg, owner, repo_name, run_id, None, conclusion).await
            {
                Ok(_) => {
                    info!(
                        target: "caduceus",
                        event = EVENT_CHECK_SUPERSEDED,
                        repo = entry.repository.full_name(),
                        pr = entry.pull_request,
                        run_id = run_id,
                        "scan supersede-completed an abandoned zombie run"
                    );
                    converge(store);
                }
                Err(err) => {
                    if err.class() == CheckLaneErrorClass::Forbidden {
                        ctx.note_forbidden();
                    }
                    warn!(
                        target: "caduceus",
                        error = %err,
                        repo = entry.repository.full_name(),
                        pr = entry.pull_request,
                        run_id = run_id,
                        "zombie supersede attempt failed; retry deferred"
                    );
                    defer(store);
                }
            }
        }
        Ok(_) => converge(store),
        Err(err) => {
            warn!(
                target: "caduceus",
                error = %err,
                repo = entry.repository.full_name(),
                pr = entry.pull_request,
                run_id = run_id,
                "zombie readback failed; retry deferred"
            );
            defer(store);
        }
    }
}

// Startup orphan sweep (once per process; also the flag-off sweep)

/// Sweep counters (logged by the poll step; not folded into the
/// sticky publication stats).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SweepStats {
    /// Superseded rows (or stale-generation runs) completed
    /// upstream as superseded.
    pub superseded_upstream: u32,
    /// Abandoned zombie runs supersede-completed upstream.
    pub zombie_cleared: u32,
    /// Running rows persisted Abandoned (static-auth sweep).
    pub running_abandoned: u32,
    /// GET readback failures (rows left unchanged).
    pub get_failures: u32,
}

/// Persist a sweep-applied fields edit with the generation
/// guard. Returns true on save.
fn sweep_save(
    store: &ReviewStore,
    repository: &RepositoryId,
    pr: u64,
    expected_generation: u64,
    edit: impl FnOnce(&mut CheckFields),
) -> bool {
    let loaded = match store.review_state(repository, pr) {
        Ok(Some(row)) => row,
        _ => return false,
    };
    if loaded.review_generation != expected_generation {
        return false;
    }
    let mut fields = CheckFields::from_review_state(&loaded);
    edit(&mut fields);
    persist_or_abort(
        store,
        repository,
        pr,
        expected_generation,
        &fields,
        "sweep persist",
    )
}

/// Reconcile unsettled check runs at startup.
/// Rerequests leave completed runs intact. A supersede without a conclusion
/// can still need a retry after a crash between the local edit and the PATCH.
/// Reads never consume attempt budget; PATCH is attempted when
/// App auth is available (flag-off included), and skipped with
/// an Abandoned persist for Running rows under static auth.
pub async fn run_startup_check_sweep(
    client: &Client,
    cfg: &Config,
    store: &ReviewStore,
    ctx: &LaneContext,
) -> SweepStats {
    let mut stats = SweepStats::default();
    let rows = match store.all_review_states() {
        Ok(rows) => rows,
        Err(err) => {
            warn!(
                target: "caduceus",
                error = %err,
                "check startup sweep state scan failed; skipping"
            );
            return stats;
        }
    };
    let patch_capable = ctx.patch_capable();
    let queue_snapshot = store.review_queue_snapshot().ok();
    let superseded_conclusion = review_conclusion_map(cfg).superseded_running;
    for row in &rows {
        let Some(run_id) = row.check_run_id else {
            continue;
        };
        if row.check_state == crate::review::CheckState::Completed
            || (row.check_state == crate::review::CheckState::Superseded
                && row.check_conclusion.is_some())
        {
            continue;
        }
        let fields = CheckFields::from_review_state(row);
        let owner = row.repository.owner.as_str();
        let repo_name = row.repository.repo.as_str();
        let detail = match get_check_run(client, owner, repo_name, run_id).await {
            Ok(detail) => detail,
            Err(err) => {
                stats.get_failures += 1;
                warn!(
                    target: "caduceus",
                    error = %err,
                    repo = row.repository.full_name(),
                    pr = row.pull_request,
                    run_id = run_id,
                    "sweep readback failed; row unchanged, next startup retries"
                );
                continue;
            }
        };
        let Some(detail) = detail else {
            continue;
        };
        let upstream_completed = detail.status.as_deref() == Some("completed");
        let current_gen = fields.check_review_generation == Some(row.review_generation);
        match fields.check_state {
            crate::review::CheckState::Superseded => {
                if upstream_completed || !patch_capable {
                    continue;
                }
                match supersede_complete(
                    client,
                    cfg,
                    owner,
                    repo_name,
                    run_id,
                    None,
                    superseded_conclusion,
                )
                .await
                {
                    Ok(_) => {
                        stats.superseded_upstream += 1;
                        let _saved = sweep_save(
                            store,
                            &row.repository,
                            row.pull_request,
                            row.review_generation,
                            |f| {
                                f.check_conclusion = Some(superseded_conclusion);
                                f.check_last_error = None;
                                f.check_last_error_class = None;
                            },
                        );
                    }
                    Err(err) => {
                        warn!(
                            target: "caduceus",
                            error = %err,
                            repo = row.repository.full_name(),
                            pr = row.pull_request,
                            run_id = run_id,
                            "sweep supersede retry failed"
                        );
                    }
                }
            }
            crate::review::CheckState::Running => {
                if current_gen {
                    if !patch_capable {
                        // Static auth can never complete the run
                        // as the App: persist Abandoned (the lane
                        // scan is gated off in this posture).
                        let saved = sweep_save(
                            store,
                            &row.repository,
                            row.pull_request,
                            row.review_generation,
                            |f| {
                                f.check_state = crate::review::CheckState::Abandoned;
                                f.check_last_error_class = Some(CheckLaneErrorClass::Forbidden);
                                f.check_next_attempt_at = None;
                            },
                        );
                        if saved {
                            stats.running_abandoned += 1;
                        }
                    }
                    // Current-generation Running under App auth:
                    // GET only — the lane scan owns completion.
                    continue;
                }
                // Stale-generation binding: supersede upstream
                // (HTTP only — the row belongs to the successor).
                if upstream_completed || !patch_capable {
                    continue;
                }
                // Successor is the CURRENT generation's head (the
                // queue target for this generation), never this
                // stale binding's own check_head_sha.
                let successor = queue_snapshot.as_ref().and_then(|queue| {
                    queue
                        .entries
                        .values()
                        .find(|entry| {
                            entry.target.repository == row.repository
                                && entry.target.pull_request == row.pull_request
                                && entry.review_generation == row.review_generation
                        })
                        .map(|entry| entry.target.head_sha.clone())
                });
                match supersede_complete(
                    client,
                    cfg,
                    owner,
                    repo_name,
                    run_id,
                    successor.as_deref(),
                    superseded_conclusion,
                )
                .await
                {
                    Ok(_) => {
                        stats.superseded_upstream += 1;
                    }
                    Err(err) => {
                        warn!(
                            target: "caduceus",
                            error = %err,
                            repo = row.repository.full_name(),
                            pr = row.pull_request,
                            run_id = run_id,
                            "sweep stale-generation supersede failed"
                        );
                    }
                }
            }
            crate::review::CheckState::Abandoned => {
                if upstream_completed || !patch_capable {
                    continue;
                }
                match supersede_complete(
                    client,
                    cfg,
                    owner,
                    repo_name,
                    run_id,
                    None,
                    superseded_conclusion,
                )
                .await
                {
                    Ok(_) => {
                        stats.zombie_cleared += 1;
                    }
                    Err(err) => {
                        warn!(
                            target: "caduceus",
                            error = %err,
                            repo = row.repository.full_name(),
                            pr = row.pull_request,
                            run_id = run_id,
                            "sweep abandoned-zombie supersede failed"
                        );
                    }
                }
            }
            _ => {}
        }
    }
    stats
}
