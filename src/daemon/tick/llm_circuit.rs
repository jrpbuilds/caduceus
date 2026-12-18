//! LLM-provider circuit for the review claim path (#615).
//!
//! Mirrors the proven pr-surface wiring (`pr_surface::admit` /
//! `observe_success` / `observe_unavailable`) for the dependency
//! review runs actually fail on: the configured LLM endpoint.
//! Rows live in the shared `circuit_state` table under scope
//! [`LLM_PROVIDER_SCOPE`] keyed by the normalised LLM origin.
//!
//! # Scope keying and accepted blast radius (D1)
//!
//! `scope_id_for` reuses `capabilities::normalise_origin` — the
//! identical derivation capability seeding uses in-claim
//! (`per_review.rs`), pinned by `llm_circuit_test`. Origin
//! rotation therefore resets circuit and ladder together instead
//! of surprising either. Accepted consequences, deliberate:
//!
//! - There is one configured `base_url` and every in-process
//!   claim uses two models (finder + verifier) through the same
//!   origin, so a model-specific 503 overload on that origin
//!   opens the one row and blocks all claims — the same blast
//!   radius the claim shape already has (a down verifier model
//!   fails every claim today). 404-class model retirements
//!   classify Terminal and are never recorded here.
//! - Distinct backends behind one origin string (a model-routed
//!   gateway on one path) share a row; host aliases / path-prefix
//!   rotation mint fresh rows (fail-open: three fresh failures
//!   to re-open) — the fragmentation the capability ladder
//!   already accepts.
//! - `None` origin (unset or unnormalisable `base_url`) skips
//!   the gate. That is safe only because client build inside the
//!   claim faults Terminal on the same inputs (mirrored
//!   rejections in the LLM client) — keep the two in step.
//!
//! # Thresholds are PROVISIONAL (telemetry sunset)
//!
//! Threshold 3, open interval 1800s, max-degraded 86400s and
//! stages [30, 120, 600] are inherited SCHED-002 defaults
//! mirrored from the pr-surface/GitHub scopes; no LLM circuit
//! telemetry exists yet to derive them from. They are sane by
//! arithmetic (the circuit is a cost damper behind retry and
//! bucket budget bounds, not a safety wall), but they are NOT
//! measured. Sunset: re-derive from circuit-transition/audit
//! telemetry once slice-2 recording has produced real LLM
//! outcomes, per the limit-defaults posture.
//!
//! # Forced probes are single-flight (F3)
//!
//! At max-degraded age `try_admit` returns
//! `MaxDegradedAgeExceeded` with no state write, so a naive
//! forced-probe mapping admits every claim in the boundary tick
//! as a probe. [`admit`] fixes this: the first max-degraded
//! admission persists a probe mark (`mark_forced_probe`) and
//! later admissions block as probe-in-flight until an outcome
//! is recorded or the mark outlives
//! [`PROBE_PENDING_SECONDS`] (PROVISIONAL: 2× the 3600s worker
//! timeout default; a mark older than a maximum-length claim
//! is treated as abandoned, e.g. daemon restart mid-probe).
//! Callers must invoke [`admit`] under the store lock (the
//! dispatch loop does) so mark-then-admit is atomic per claim.
//!
//! # Delay policy (D3, deferred wiring)
//!
//! Blocked claims keep the flat `retry_backoff_seconds` requeue
//! for now. When stage-based delays land (slice 3), stages MUST
//! be indexed from threshold crossing — see
//! [`stage_delay_seconds`] — never from the first failure.
//!
//! # Slice status
//!
//! Slice 1: helpers, gate check at dispatch 6.5a.2, probing
//! binding threaded into the claim. Slice 2: recording wired
//! at the in-process engine arms — success recorded before
//! publish, Infrastructure failures counted, every probe
//! outcome audit-emitted including Open→Open. Slice 3: after
//! K=3 consecutive failed probes the dispatch arm sweeps
//! claims to NeedsAttention per-entry (single-flight marking
//! preserved: one discovery re-probe per pending window), so
//! recovery is still found automatically after an operator
//! fixes the endpoint and requeues. The gate also covers
//! OCI-engine claims; recording is in-process only (accepted
//! asymmetry, D5).
//!
//! # Exhaustion sweep (hybrid D4)
//!
//! While Open, every recorded failure is a probe failure
//! (ordinary admissions are Skip or probing), so
//! `consecutive_failures - failure_threshold` counts
//! consecutive failed probes since opening; any success —
//! ordinary or probe — resets it. At
//! [`MAX_DEGRADED_PROBE_FAILURES`] [`admit`] returns
//! [`LlmAdmission::Exhausted`] and the dispatch arm finishes
//! the claim NeedsAttention instead of requeueing. The sweep
//! is per-entry at claim time (never bulk): the backlog drains
//! quota-bounded with zero LLM spend, and a single-flight
//! discovery probe still runs once per pending window so
//! healing is discovered without operator action on the
//! circuit row itself.

use std::sync::{Arc, Mutex};

use crate::daemon::orchestration::Clock;
use crate::infra::error::CaduceusResult;
use crate::llm::capabilities;
use crate::runtime::audit::record_circuit_transition;
use crate::scheduler::circuit::{AdmissionResult, CircuitState, CircuitStore};

/// Circuit scope for LLM-provider rows. Shares the `"provider"`
/// scope string with the legacy GitHub-dependency check; the
/// `scope_id` namespaces differ (normalised LLM origin vs the
/// literal `"github"`), so rows never collide.
pub const LLM_PROVIDER_SCOPE: &str = "provider";

/// How long a forced-probe mark counts as in-flight. PROVISIONAL
/// (see module doc): 2× the 3600s worker-timeout default.
pub const PROBE_PENDING_SECONDS: i64 = 7200;

/// Consecutive failed probes (half-open or forced, no
/// intervening success) after which claims sweep to
/// NeedsAttention instead of launching (hybrid D4, slice 3).
/// PROVISIONAL with the thresholds above. The count is
/// `consecutive_failures - failure_threshold` while Open: the
/// threshold failures open the row, every later recorded
/// failure is a probe failure, and any success resets the
/// streak to zero.
pub const MAX_DEGRADED_PROBE_FAILURES: u32 = 3;

/// Normalised LLM origin for circuit keying: the identical
/// derivation capability seeding uses in-claim. `None` (unset or
/// unnormalisable) means the gate is skipped for the tick.
pub fn scope_id_for(base_url: Option<&str>) -> Option<String> {
    base_url.and_then(capabilities::normalise_origin)
}

/// Whether the caller may launch a claim against the LLM origin.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LlmAdmission {
    /// Proceed. `probing` is true for half-open and max-degraded
    /// forced probes: the outcome must be recorded via the probe
    /// path (`observe_failure(..., probing = true)`), not the
    /// ordinary failure counter.
    Go { probing: bool },
    /// Circuit open (or a forced probe already in flight); do
    /// not launch. `retry_after` mirrors the store's own
    /// accounting so the synthesized `CircuitOpen` error stays
    /// truthful.
    Skip {
        retry_after: i64,
        probe_in_flight: bool,
    },
    /// K consecutive probes have failed (module doc): do not
    /// launch and do not requeue — the dispatch arm sweeps the
    /// claim to NeedsAttention. `retry_after` is the remaining
    /// pending window before a discovery re-probe is admitted;
    /// the row fields echo the exhausted record for the
    /// needs-attention audit event.
    Exhausted {
        retry_after: i64,
        consecutive_failures: u32,
        last_failure_at: Option<i64>,
        opened_at: Option<i64>,
    },
}

/// Store handle threaded into a spawned review claim beside the
/// pool admission guard: the origin this claim was admitted
/// against plus whether admission was a probe. Slice 2 records
/// the engine outcome through this binding; slice 1 threads it
/// inertly. `None` at the seam (tests) skips recording.
#[derive(Debug)]
pub struct LlmProbeBinding {
    pub store: Arc<Mutex<CircuitStore>>,
    pub origin: String,
    pub probing: bool,
}

/// Outcome of recording an LLM failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LlmObserveOutcome {
    /// True when this was the first consecutive failure.
    pub first_failure: bool,
    /// True when this failure transitioned Closed → Open.
    pub just_opened: bool,
    /// Consecutive failures after the write.
    pub consecutive_failures: u32,
}

/// Map a `try_admit` result into an [`LlmAdmission`], with
/// single-flight forced probes at max-degraded age (module doc).
/// Callers hold the store lock around this call.
pub fn admit(
    store: &CircuitStore,
    clock: &dyn Clock,
    origin: &str,
) -> CaduceusResult<LlmAdmission> {
    let prior = store.get_record(LLM_PROVIDER_SCOPE, origin)?;
    if let Some(record) = &prior {
        if record.state == CircuitState::Open {
            let now = clock.now_unix();
            let exhausted_floor = store.config().failure_threshold + MAX_DEGRADED_PROBE_FAILURES;
            if record.consecutive_failures >= exhausted_floor {
                // K consecutive probe failures: sweep instead
                // of launching, unless the last probe mark has
                // aged out of the pending window — then fall
                // through so one discovery probe runs (a success
                // resets the streak and restores ordinary flow).
                // The fresh-mark condition preserves slice-1
                // single-flight: exhausted claims never stampede
                // a second probe inside the window.
                let fresh_mark = record
                    .last_probe_at
                    .is_some_and(|marked| now - marked < PROBE_PENDING_SECONDS);
                if fresh_mark {
                    let marked = record.last_probe_at.expect("fresh mark implies present");
                    return Ok(LlmAdmission::Exhausted {
                        retry_after: (PROBE_PENDING_SECONDS - (now - marked))
                            .clamp(0, PROBE_PENDING_SECONDS),
                        consecutive_failures: record.consecutive_failures,
                        last_failure_at: record.last_failure_at,
                        opened_at: record.opened_at,
                    });
                }
            }
            if let (Some(opened_at), Some(marked_at)) = (record.opened_at, record.last_probe_at) {
                let max_degraded = store.config().max_degraded_seconds as i64;
                // A mark stamped after the row opened, with no
                // outcome recorded since (an outcome refreshes
                // `opened_at` past the mark or clears it),
                // counts as a probe in flight while fresh.
                if marked_at > opened_at && now >= opened_at + max_degraded {
                    let elapsed = now - marked_at;
                    if elapsed < PROBE_PENDING_SECONDS {
                        return Ok(LlmAdmission::Skip {
                            retry_after: (PROBE_PENDING_SECONDS - elapsed)
                                .clamp(0, PROBE_PENDING_SECONDS),
                            probe_in_flight: true,
                        });
                    }
                }
            }
        }
    }
    let prior_state = prior.as_ref().map(|record| record.state);
    match store.try_admit(LLM_PROVIDER_SCOPE, origin, clock)? {
        AdmissionResult::CircuitOpen {
            retry_after,
            probe_in_flight,
        } => Ok(LlmAdmission::Skip {
            retry_after,
            probe_in_flight,
        }),
        AdmissionResult::NoCircuit => Ok(LlmAdmission::Go { probing: false }),
        AdmissionResult::MaxDegradedAgeExceeded => {
            store.mark_forced_probe(LLM_PROVIDER_SCOPE, origin, clock)?;
            Ok(LlmAdmission::Go { probing: true })
        }
        AdmissionResult::Admitted => {
            let probing = matches!(
                prior_state,
                Some(CircuitState::Open | CircuitState::HalfOpen)
            );
            Ok(LlmAdmission::Go { probing })
        }
    }
}

/// Clear a partial failure streak after a successful engine run.
/// Healthy origins with no row are a no-op so healthy claims do
/// not write `circuit_state` every run. Mirrors
/// `pr_surface::observe_success`.
pub fn observe_success(
    store: &CircuitStore,
    clock: &dyn Clock,
    origin: &str,
) -> CaduceusResult<()> {
    let Some(record) = store.get_record(LLM_PROVIDER_SCOPE, origin)? else {
        return Ok(());
    };
    if record.state == CircuitState::Closed && record.consecutive_failures == 0 {
        return Ok(());
    }
    let from = record.state;
    store.record_probe_result(LLM_PROVIDER_SCOPE, origin, true, clock)?;
    if from != CircuitState::Closed {
        record_circuit_transition(
            LLM_PROVIDER_SCOPE,
            origin,
            &from,
            &CircuitState::Closed,
            clock,
        );
    }
    Ok(())
}

/// Record an LLM-originated failure at the in-process engine
/// arms. Probing failures reopen via
/// `record_probe_result(false)`; ordinary failures count toward
/// the threshold. Mirrors `pr_surface::observe_unavailable`
/// minus the reason discriminator, plus one deliberate
/// divergence: EVERY probe outcome emits a transition audit
/// event, including Open→Open forced-probe failures — a
/// permanently dead endpoint must not cycle invisibly at
/// max-degraded age (hybrid D4).
pub fn observe_failure(
    store: &CircuitStore,
    clock: &dyn Clock,
    origin: &str,
    probing: bool,
) -> CaduceusResult<LlmObserveOutcome> {
    let prior = store.get_record(LLM_PROVIDER_SCOPE, origin)?;
    let from = prior
        .as_ref()
        .map(|record| record.state)
        .unwrap_or(CircuitState::Closed);
    let prior_failures = prior.as_ref().map(|r| r.consecutive_failures).unwrap_or(0);

    if probing {
        store.record_probe_result(LLM_PROVIDER_SCOPE, origin, false, clock)?;
    } else {
        store.record_failure(LLM_PROVIDER_SCOPE, origin, clock)?;
    }

    let record = store
        .get_record(LLM_PROVIDER_SCOPE, origin)?
        .ok_or_else(|| {
            crate::infra::error::CaduceusError::Other(format!(
                "llm_circuit: missing row after write for {origin}"
            ))
        })?;
    let just_opened = from == CircuitState::Closed && record.state == CircuitState::Open;
    // Every probe outcome is auditable (Open→Open included);
    // ordinary failures emit only on the Closed→Open edge.
    if just_opened || probing {
        record_circuit_transition(LLM_PROVIDER_SCOPE, origin, &from, &record.state, clock);
    }

    Ok(LlmObserveOutcome {
        first_failure: prior_failures == 0 && !probing,
        just_opened,
        consecutive_failures: record.consecutive_failures,
    })
}

/// Backoff stage delay for a failure streak, indexed from
/// threshold crossing: the first failure at/after the threshold
/// maps to stage 0, clamped at the last stage. Below threshold
/// (or with no stages) there is no stage delay. Not yet wired
/// into the requeue delay (slice 3, D3); pinned now so the
/// indexing rule cannot drift when it is.
pub fn stage_delay_seconds(
    consecutive_failures: u32,
    failure_threshold: u32,
    stages: &[u64],
) -> Option<u64> {
    if stages.is_empty() || consecutive_failures < failure_threshold {
        return None;
    }
    let stage = (consecutive_failures - failure_threshold) as usize;
    Some(stages[stage.min(stages.len() - 1)])
}
