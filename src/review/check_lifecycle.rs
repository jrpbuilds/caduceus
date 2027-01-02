//! Pure check-lifecycle state machine.
//!
//! Total, I/O-free transitions over the nine persisted check fields
//! that ride the per-PR [`super::ReviewState`] row. No clock reads
//! (`now` is an input), no config reads (the conclusion map is an
//! input), no HTTP types. Callers execute the returned
//! [`CheckEffect`]s; the FSM never touches publication (sticky)
//! fields.
//!
//! Outcome *derivation* (which severities count as
//! warnings/blocking, the partial predicate) belongs to the wiring
//! layer — this module takes the constructed [`CheckOutcome`] and
//! flags as given, re-checking only the partial-never-overrides-Fail
//! hard rule.

use chrono::{DateTime, Duration, Utc};

use super::{CheckConclusion, CheckLaneErrorClass, CheckState};

/// The nine persisted check-lane fields of a `ReviewState` row, as
/// one bundle so transitions stay pure value-in/value-out.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct CheckFields {
    pub check_state: CheckState,
    pub check_head_sha: Option<String>,
    pub check_run_id: Option<u64>,
    pub check_review_generation: Option<u64>,
    pub check_conclusion: Option<CheckConclusion>,
    pub check_last_error: Option<String>,
    pub check_last_error_class: Option<CheckLaneErrorClass>,
    pub check_attempt_count: u32,
    pub check_next_attempt_at: Option<DateTime<Utc>>,
}

impl CheckFields {
    /// Snapshot the check fields from a persisted row.
    pub fn from_review_state(state: &super::ReviewState) -> Self {
        Self {
            check_state: state.check_state,
            check_head_sha: state.check_head_sha.clone(),
            check_run_id: state.check_run_id,
            check_review_generation: state.check_review_generation,
            check_conclusion: state.check_conclusion,
            check_last_error: state.check_last_error.clone(),
            check_last_error_class: state.check_last_error_class,
            check_attempt_count: state.check_attempt_count,
            check_next_attempt_at: state.check_next_attempt_at,
        }
    }

    /// Write the bundle back onto a persisted row. Publication and
    /// sticky fields are never touched.
    pub fn apply_to(&self, state: &mut super::ReviewState) {
        state.check_state = self.check_state;
        state.check_head_sha = self.check_head_sha.clone();
        state.check_run_id = self.check_run_id;
        state.check_review_generation = self.check_review_generation;
        state.check_conclusion = self.check_conclusion;
        state.check_last_error = self.check_last_error.clone();
        state.check_last_error_class = self.check_last_error_class;
        state.check_attempt_count = self.check_attempt_count;
        state.check_next_attempt_at = self.check_next_attempt_at;
    }

    /// Defaults for a successor generation: `NeverStarted` with the
    /// generation bound, every other check field cleared. The reset
    /// drops the old run id locally; supersession of the previous
    /// binding upstream is the check-lane scan's job — it reads the
    /// predecessor head from history and supersede-completes its
    /// live run before the successor POST — with the startup sweep
    /// covering stale-generation bindings that were never reset.
    pub fn reset_for_generation(generation: u64) -> Self {
        Self {
            check_review_generation: Some(generation),
            ..Self::default()
        }
    }

    fn is_terminal(&self) -> bool {
        matches!(
            self.check_state,
            CheckState::Completed | CheckState::Superseded | CheckState::Abandoned
        )
    }
}

/// Constructed review outcome handed to `Complete` (the wiring layer
/// derives this from verdict + run meta). `Partial` is `has_fail = false` by
/// construction; the FSM re-checks the flag anyway.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CheckOutcome {
    PassClean {
        findings: usize,
    },
    PassSuggestions {
        suggestions: usize,
    },
    PassWarnings {
        findings: usize,
    },
    Fail {
        blocking: usize,
    },
    Partial {
        verdict_word: String,
        findings: usize,
    },
    Degraded {
        verdict_word: String,
        findings: usize,
    },
    Provisional,
    ExecutionError,
    Skipped,
}

/// Why an external event invalidated the check (PR closed/merged).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ExternalReason {
    ClosedMerged,
}

/// FSM inputs. Every event carries the review generation it belongs
/// to; a generation mismatch rejects unchanged.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CheckEvent {
    RecordIntent {
        head_sha: String,
        generation: u64,
    },
    Created {
        run_id: u64,
        head_sha: String,
        generation: u64,
    },
    Adopted {
        run_id: u64,
        head_sha: String,
        generation: u64,
    },
    Complete {
        outcome: CheckOutcome,
        has_fail: bool,
        generation: u64,
        now: DateTime<Utc>,
    },
    Supersede {
        successor_head_sha: Option<String>,
        generation: u64,
    },
    OperatorCancel {
        generation: u64,
    },
    DeadlineExceeded {
        generation: u64,
        now: DateTime<Utc>,
    },
    LaneFailure {
        class: CheckLaneErrorClass,
        retry_after: Option<Duration>,
        generation: u64,
        now: DateTime<Utc>,
    },
    AdoptMissed {
        generation: u64,
    },
    ExternalInvalidation {
        reason: ExternalReason,
        generation: u64,
    },
    ResetForGeneration {
        generation: u64,
    },
}

impl CheckEvent {
    fn generation(&self) -> u64 {
        match self {
            CheckEvent::RecordIntent { generation, .. }
            | CheckEvent::Created { generation, .. }
            | CheckEvent::Adopted { generation, .. }
            | CheckEvent::Complete { generation, .. }
            | CheckEvent::Supersede { generation, .. }
            | CheckEvent::OperatorCancel { generation }
            | CheckEvent::DeadlineExceeded { generation, .. }
            | CheckEvent::LaneFailure { generation, .. }
            | CheckEvent::AdoptMissed { generation }
            | CheckEvent::ExternalInvalidation { generation, .. }
            | CheckEvent::ResetForGeneration { generation } => *generation,
        }
    }
}

/// Effects the caller executes after persisting the returned
/// fields. `RejectStale` and `None` never mutate.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CheckEffect {
    /// No GitHub effect.
    None,
    /// No run exists to act on; create one first (then complete).
    CreateFirst,
    /// Run id/head accepted; persist before any publish step.
    PersistThenPublish,
    /// PATCH the run to `completed` with this conclusion + title.
    CompletePatch {
        conclusion: CheckConclusion,
        title: String,
    },
    /// PATCH the run to `completed` as superseded.
    CompleteSuperseded {
        conclusion: CheckConclusion,
        successor_head_sha: Option<String>,
    },
    /// Terminal locally; no GitHub object exists to PATCH.
    LocalTerminal,
    /// Retry after the stamped `check_next_attempt_at`.
    RetryScheduled { next_attempt_at: DateTime<Utc> },
    /// Refresh the installation token, then retry once.
    RefreshTokenThenRetry,
    /// List-adopt once before any recreate (404 recovery).
    AdoptOnce,
    /// Terminal-for-lane: abandon this run's check; sticky intact.
    AbandonLane,
    /// Generation/head mismatch; fields returned unchanged.
    RejectStale,
}

/// The ruled conclusion choices for the non-fail rows (flipping a
/// ruling changes these defaults, not the FSM).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ConclusionMap {
    pub pass_suggestions: CheckConclusion,
    pub pass_warnings: CheckConclusion,
    pub partial: CheckConclusion,
    pub degraded: CheckConclusion,
    pub execution_error: CheckConclusion,
    pub superseded_running: CheckConclusion,
}

impl Default for ConclusionMap {
    fn default() -> Self {
        Self {
            pass_suggestions: CheckConclusion::Success,
            pass_warnings: CheckConclusion::Neutral,
            partial: CheckConclusion::Neutral,
            degraded: CheckConclusion::Neutral,
            execution_error: CheckConclusion::Failure,
            superseded_running: CheckConclusion::Neutral,
        }
    }
}

/// Cap a title at 255 chars, truncating the variable tail segment
/// (verdict word / count suffix) so the fixed prefix — and with it
/// any count digits placed in the tail — survives intact.
fn cap_title(prefix: &str, tail: &str) -> String {
    let full = format!("{prefix}{tail}");
    if full.chars().count() <= 255 {
        return full;
    }
    let keep = 255usize.saturating_sub(prefix.chars().count());
    format!("{prefix}{}", tail.chars().take(keep).collect::<String>())
}

fn partial_or_degraded_tail(verdict_word: &str, findings: usize) -> String {
    if findings == 0 {
        verdict_word.to_string()
    } else if findings == 1 {
        format!("{verdict_word} (1 finding)")
    } else {
        format!("{verdict_word} ({findings} findings)")
    }
}

/// Title for an outcome. `map` is accepted for
/// signature symmetry with the conclusion rules; titles do not
/// depend on it.
pub fn check_title_for(outcome: &CheckOutcome, _map: &ConclusionMap) -> String {
    match outcome {
        CheckOutcome::PassClean { findings } => {
            cap_title("Pass — ", &format!("{findings} findings"))
        }
        CheckOutcome::PassSuggestions { suggestions } => {
            let noun = if *suggestions == 1 {
                "suggestion"
            } else {
                "suggestions"
            };
            cap_title("Pass — ", &format!("{suggestions} {noun}"))
        }
        CheckOutcome::PassWarnings { findings } => {
            cap_title("Pass with warnings — ", &format!("{findings} finding(s)"))
        }
        CheckOutcome::Fail { blocking } => {
            cap_title("Fail — ", &format!("{blocking} blocking finding(s)"))
        }
        CheckOutcome::Partial {
            verdict_word,
            findings,
        } => cap_title(
            "Partial — ",
            &partial_or_degraded_tail(verdict_word, *findings),
        ),
        CheckOutcome::Degraded {
            verdict_word,
            findings,
        } => cap_title(
            "Degraded — ",
            &partial_or_degraded_tail(verdict_word, *findings),
        ),
        CheckOutcome::Provisional => "Review in progress".to_string(),
        CheckOutcome::ExecutionError => "Error — review did not complete".to_string(),
        CheckOutcome::Skipped => "Skipped".to_string(),
    }
}

/// Conclusion for a `Complete` event. `Provisional` publishes
/// nothing (`None`); `has_fail` forces `Failure` over every other
/// row (partial never overrides Fail); `cancelled`/`timed_out` are
/// never minted here — only OperatorCancel/DeadlineExceeded mint
/// them.
fn conclusion_for(
    outcome: &CheckOutcome,
    has_fail: bool,
    map: &ConclusionMap,
) -> Option<CheckConclusion> {
    if matches!(outcome, CheckOutcome::Provisional) {
        return None;
    }
    if has_fail {
        return Some(CheckConclusion::Failure);
    }
    Some(match outcome {
        CheckOutcome::PassClean { .. } => CheckConclusion::Success,
        CheckOutcome::PassSuggestions { .. } => map.pass_suggestions,
        CheckOutcome::PassWarnings { .. } => map.pass_warnings,
        CheckOutcome::Partial { .. } => map.partial,
        CheckOutcome::Fail { .. } => CheckConclusion::Failure,
        CheckOutcome::Degraded { .. } => map.degraded,
        CheckOutcome::Provisional => unreachable!("handled above"),
        CheckOutcome::ExecutionError => map.execution_error,
        CheckOutcome::Skipped => CheckConclusion::Neutral,
    })
}

/// Retry budget (spec): 3 attempts per publish sequence, backoff
/// 1s/4s/15s honouring `Retry-After` capped at 3600s. The third
/// non-rate-limit failure abandons the lane instead of
/// scheduling. A typed rate-limit wait (`retry_after`) does not
/// consume that budget, so an active window cannot abandon the
/// lane after three clamped retries.
const MAX_ATTEMPTS: u32 = 3;
const BACKOFF_SECS: [i64; 3] = [1, 4, 15];
const RETRY_AFTER_CAP_SECS: i64 = 3600;

fn backoff_for(attempt: u32) -> Duration {
    // attempt is 1-based (the failure just counted).
    let idx = (attempt.saturating_sub(1) as usize).min(BACKOFF_SECS.len() - 1);
    Duration::seconds(BACKOFF_SECS[idx])
}

/// Shared lane-failure disposition from `Running`/`Queued`. State is
/// preserved unless the lane abandons; `check_last_error` text is
/// the caller's to stamp (the event carries class only).
fn lane_failure(
    fields: &CheckFields,
    class: CheckLaneErrorClass,
    retry_after: Option<Duration>,
    now: DateTime<Utc>,
) -> (CheckFields, CheckEffect) {
    let attempt = fields.check_attempt_count.saturating_add(1);
    let mut next = fields.clone();
    next.check_attempt_count = attempt;
    next.check_last_error_class = Some(class);

    let abandon = |next: &mut CheckFields| {
        next.check_state = CheckState::Abandoned;
        next.check_next_attempt_at = None;
        next.clone()
    };

    match class {
        CheckLaneErrorClass::Forbidden | CheckLaneErrorClass::Validation => {
            (abandon(&mut next), CheckEffect::AbandonLane)
        }
        CheckLaneErrorClass::Unauthorized => {
            // One token-refresh retry per publish sequence: the
            // refresh is consumed once `Unauthorized` is the stamped
            // class; a repeat falls straight to abandonment.
            if fields.check_last_error_class == Some(CheckLaneErrorClass::Unauthorized) {
                (abandon(&mut next), CheckEffect::AbandonLane)
            } else {
                next.check_next_attempt_at = None;
                (next, CheckEffect::RefreshTokenThenRetry)
            }
        }
        CheckLaneErrorClass::NotFound => {
            if attempt >= MAX_ATTEMPTS {
                (abandon(&mut next), CheckEffect::AbandonLane)
            } else {
                (next, CheckEffect::AdoptOnce)
            }
        }
        CheckLaneErrorClass::Retryable | CheckLaneErrorClass::Transport => {
            // Typed rate limits carry `retry_after`; keep the
            // attempt budget for genuine retryable failures.
            let floor = if retry_after.is_some() {
                next.check_attempt_count = fields.check_attempt_count;
                backoff_for(fields.check_attempt_count.saturating_add(1))
            } else if attempt >= MAX_ATTEMPTS {
                return (abandon(&mut next), CheckEffect::AbandonLane);
            } else {
                backoff_for(attempt)
            };
            let honour = retry_after.unwrap_or_default();
            let wait = floor
                .max(honour)
                .min(Duration::seconds(RETRY_AFTER_CAP_SECS));
            let next_at = now + wait;
            next.check_next_attempt_at = Some(next_at);
            (
                next,
                CheckEffect::RetryScheduled {
                    next_attempt_at: next_at,
                },
            )
        }
    }
}

/// One FSM step. Pure and total: mismatches return the input fields
/// unchanged with `RejectStale`; terminal states ignore every event
/// except `ResetForGeneration`.
pub fn transition(
    fields: &CheckFields,
    event: &CheckEvent,
    map: &ConclusionMap,
) -> (CheckFields, CheckEffect) {
    // Successor reset: only a strictly newer generation lands.
    if let CheckEvent::ResetForGeneration { generation } = event {
        if let Some(bound) = fields.check_review_generation {
            if *generation <= bound {
                return (fields.clone(), CheckEffect::RejectStale);
            }
        }
        return (
            CheckFields::reset_for_generation(*generation),
            CheckEffect::None,
        );
    }

    // Stale-generation guard (parity with stale publication).
    if let Some(bound) = fields.check_review_generation {
        if bound != event.generation() {
            return (fields.clone(), CheckEffect::RejectStale);
        }
    }

    // Terminal states absorb everything else.
    if fields.is_terminal() {
        return (fields.clone(), CheckEffect::None);
    }

    match event {
        CheckEvent::ResetForGeneration { .. } => unreachable!("handled above"),
        CheckEvent::RecordIntent {
            head_sha,
            generation,
        } => record_intent(fields, head_sha, *generation),
        CheckEvent::Created {
            run_id,
            head_sha,
            generation,
        } => created(fields, *run_id, head_sha, *generation),
        CheckEvent::Adopted {
            run_id,
            head_sha,
            generation,
        } => adopted(fields, *run_id, head_sha, *generation),
        CheckEvent::Complete {
            outcome, has_fail, ..
        } => complete(fields, outcome, *has_fail, map),
        CheckEvent::Supersede {
            successor_head_sha, ..
        } => supersede(fields, successor_head_sha.as_deref(), map),
        CheckEvent::OperatorCancel { .. } => operator_cancel(fields),
        CheckEvent::DeadlineExceeded { .. } => deadline(fields),
        CheckEvent::LaneFailure {
            class,
            retry_after,
            now,
            ..
        } => match fields.check_state {
            CheckState::Running | CheckState::Queued => {
                lane_failure(fields, *class, *retry_after, *now)
            }
            _ => (fields.clone(), CheckEffect::RejectStale),
        },
        CheckEvent::AdoptMissed { .. } => adopt_missed(fields),
        CheckEvent::ExternalInvalidation { .. } => external_invalidation(fields, map),
    }
}

fn record_intent(
    fields: &CheckFields,
    head_sha: &str,
    generation: u64,
) -> (CheckFields, CheckEffect) {
    match fields.check_state {
        CheckState::NeverStarted => {
            let mut next = fields.clone();
            next.check_state = CheckState::Queued;
            next.check_head_sha = Some(head_sha.to_string());
            next.check_review_generation = Some(generation);
            next.check_run_id = None;
            next.check_conclusion = None;
            next.check_last_error = None;
            next.check_last_error_class = None;
            next.check_attempt_count = 0;
            next.check_next_attempt_at = None;
            (next, CheckEffect::None)
        }
        CheckState::Queued | CheckState::Running => {
            // Finalize-twice: same head updates in place, never a
            // second create; a different head is a stale intent.
            if fields.check_head_sha.as_deref() == Some(head_sha) {
                (fields.clone(), CheckEffect::None)
            } else {
                (fields.clone(), CheckEffect::RejectStale)
            }
        }
        _ => (fields.clone(), CheckEffect::RejectStale),
    }
}

fn created(
    fields: &CheckFields,
    run_id: u64,
    head_sha: &str,
    generation: u64,
) -> (CheckFields, CheckEffect) {
    if fields.check_state != CheckState::Queued {
        // Already bound (Running) or no intent recorded: one
        // non-completed check per PR, never a second create.
        return (fields.clone(), CheckEffect::RejectStale);
    }
    if fields.check_head_sha.as_deref() != Some(head_sha) {
        return (fields.clone(), CheckEffect::RejectStale);
    }
    let mut next = fields.clone();
    next.check_state = CheckState::Running;
    next.check_head_sha = Some(head_sha.to_string());
    next.check_run_id = Some(run_id);
    next.check_review_generation = Some(generation);
    next.check_conclusion = None;
    next.check_last_error = None;
    next.check_last_error_class = None;
    next.check_attempt_count = 0;
    next.check_next_attempt_at = None;
    (next, CheckEffect::PersistThenPublish)
}

/// Adoption of a discovered live run. From `Queued` (intent
/// recorded) this binds exactly like `Created`. From
/// `Running` with the same run id and head it is an
/// idempotent no-op: the binding is already correct (the
/// create response was lost after the run was created), and
/// rejecting it would strand the upstream run with no path
/// to bind, complete, or supersede it.
fn adopted(
    fields: &CheckFields,
    run_id: u64,
    head_sha: &str,
    generation: u64,
) -> (CheckFields, CheckEffect) {
    match fields.check_state {
        CheckState::Running
            if fields.check_run_id == Some(run_id)
                && fields.check_head_sha.as_deref() == Some(head_sha) =>
        {
            (fields.clone(), CheckEffect::None)
        }
        _ => created(fields, run_id, head_sha, generation),
    }
}

fn complete(
    fields: &CheckFields,
    outcome: &CheckOutcome,
    has_fail: bool,
    map: &ConclusionMap,
) -> (CheckFields, CheckEffect) {
    match fields.check_state {
        CheckState::Running => {
            let Some(conclusion) = conclusion_for(outcome, has_fail, map) else {
                // Provisional: stays in progress, nothing published.
                return (fields.clone(), CheckEffect::None);
            };
            let mut next = fields.clone();
            next.check_state = CheckState::Completed;
            next.check_conclusion = Some(conclusion);
            next.check_last_error = None;
            next.check_last_error_class = None;
            next.check_next_attempt_at = None;
            let title = check_title_for(outcome, map);
            (next, CheckEffect::CompletePatch { conclusion, title })
        }
        // No run exists to complete: the caller creates first
        // (create-fail/deadline-from-queued path included).
        CheckState::NeverStarted | CheckState::Queued => (fields.clone(), CheckEffect::CreateFirst),
        _ => (fields.clone(), CheckEffect::None),
    }
}

fn supersede(
    fields: &CheckFields,
    successor_head_sha: Option<&str>,
    map: &ConclusionMap,
) -> (CheckFields, CheckEffect) {
    match fields.check_state {
        CheckState::Running => {
            let mut next = fields.clone();
            next.check_state = CheckState::Superseded;
            next.check_conclusion = Some(map.superseded_running);
            next.check_last_error = None;
            next.check_last_error_class = None;
            next.check_next_attempt_at = None;
            (
                next,
                CheckEffect::CompleteSuperseded {
                    conclusion: map.superseded_running,
                    successor_head_sha: successor_head_sha.map(str::to_string),
                },
            )
        }
        CheckState::NeverStarted | CheckState::Queued => {
            let mut next = fields.clone();
            next.check_state = CheckState::Superseded;
            next.check_conclusion = None;
            next.check_last_error = None;
            next.check_last_error_class = None;
            next.check_next_attempt_at = None;
            (next, CheckEffect::LocalTerminal)
        }
        _ => (fields.clone(), CheckEffect::None),
    }
}

fn operator_cancel(fields: &CheckFields) -> (CheckFields, CheckEffect) {
    match fields.check_state {
        CheckState::Running => {
            let mut next = fields.clone();
            next.check_state = CheckState::Completed;
            next.check_conclusion = Some(CheckConclusion::Cancelled);
            next.check_last_error = None;
            next.check_last_error_class = None;
            next.check_next_attempt_at = None;
            (
                next,
                CheckEffect::CompletePatch {
                    conclusion: CheckConclusion::Cancelled,
                    title: "Cancelled".to_string(),
                },
            )
        }
        CheckState::NeverStarted | CheckState::Queued => {
            let mut next = fields.clone();
            next.check_state = CheckState::Superseded;
            next.check_conclusion = None;
            next.check_last_error = None;
            next.check_last_error_class = None;
            next.check_next_attempt_at = None;
            (next, CheckEffect::LocalTerminal)
        }
        _ => (fields.clone(), CheckEffect::None),
    }
}

fn deadline(fields: &CheckFields) -> (CheckFields, CheckEffect) {
    match fields.check_state {
        CheckState::Running => {
            let mut next = fields.clone();
            next.check_state = CheckState::Completed;
            next.check_conclusion = Some(CheckConclusion::TimedOut);
            next.check_last_error = None;
            next.check_last_error_class = None;
            next.check_next_attempt_at = None;
            (
                next,
                CheckEffect::CompletePatch {
                    conclusion: CheckConclusion::TimedOut,
                    title: "Timed out".to_string(),
                },
            )
        }
        // Create-first then complete: a created-then-timed-out run
        // is the honest record, not a silent local drop.
        CheckState::NeverStarted | CheckState::Queued => (fields.clone(), CheckEffect::CreateFirst),
        _ => (fields.clone(), CheckEffect::None),
    }
}

fn adopt_missed(fields: &CheckFields) -> (CheckFields, CheckEffect) {
    match fields.check_state {
        CheckState::Running => {
            // First miss: the run is gone upstream; recreate once.
            // The stamped NotFound class is retained — it is the
            // recreate-once marker (no extra persisted count).
            let mut next = fields.clone();
            next.check_state = CheckState::Queued;
            next.check_run_id = None;
            next.check_next_attempt_at = None;
            (next, CheckEffect::CreateFirst)
        }
        CheckState::Queued => {
            if fields.check_last_error_class == Some(CheckLaneErrorClass::NotFound) {
                let mut next = fields.clone();
                next.check_state = CheckState::Abandoned;
                next.check_next_attempt_at = None;
                (next, CheckEffect::AbandonLane)
            } else {
                (fields.clone(), CheckEffect::CreateFirst)
            }
        }
        _ => (fields.clone(), CheckEffect::RejectStale),
    }
}

fn external_invalidation(fields: &CheckFields, map: &ConclusionMap) -> (CheckFields, CheckEffect) {
    match fields.check_state {
        CheckState::Running => {
            let mut next = fields.clone();
            next.check_state = CheckState::Superseded;
            next.check_conclusion = Some(map.superseded_running);
            next.check_last_error = None;
            next.check_last_error_class = None;
            next.check_next_attempt_at = None;
            (
                next,
                CheckEffect::CompleteSuperseded {
                    conclusion: map.superseded_running,
                    successor_head_sha: None,
                },
            )
        }
        CheckState::NeverStarted | CheckState::Queued => {
            let mut next = fields.clone();
            next.check_state = CheckState::Superseded;
            next.check_conclusion = None;
            next.check_last_error = None;
            next.check_last_error_class = None;
            next.check_next_attempt_at = None;
            (next, CheckEffect::LocalTerminal)
        }
        _ => (fields.clone(), CheckEffect::None),
    }
}

/// Startup orphan disposition (flag-off / restart sweep): a
/// `Running` row is supersede-completed (never left `in_progress`
/// upstream forever); `Queued` resumes its intent.
pub fn orphan_disposition(fields: &CheckFields, map: &ConclusionMap) -> CheckEffect {
    match fields.check_state {
        CheckState::Running => CheckEffect::CompleteSuperseded {
            conclusion: map.superseded_running,
            successor_head_sha: None,
        },
        CheckState::Queued => CheckEffect::CreateFirst,
        CheckState::NeverStarted
        | CheckState::Completed
        | CheckState::Superseded
        | CheckState::Abandoned => CheckEffect::None,
    }
}
