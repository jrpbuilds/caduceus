//! LLM-provider circuit for the review claim path.
//!
//! Rows in shared `circuit_state` under [`LLM_PROVIDER_SCOPE`], keyed by normalised origin
//! via `capabilities::normalise_origin` — the same derivation capability seeding uses, so
//! rotation resets both. One row per origin: a model overload blocks every claim on that
//! origin, backends behind one origin share a row, aliases mint fresh rows (fail-open).
//! A `None` origin skips the gate, safe only because client build faults Terminal on the
//! same inputs — keep in step. Forced probes are single-flight: first max-degraded [`admit`]
//! persists a mark; later claims block until an outcome or [`PROBE_PENDING_SECONDS`] elapses.
//! Callers hold the store lock around [`admit`]. Gate covers OCI claims;
//! recording covers in-process and binary-OCI engine outcomes.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use crate::daemon::orchestration::Clock;
use crate::infra::error::CaduceusResult;
use crate::llm::capabilities;
use crate::runtime::audit::record_circuit_transition;
use crate::scheduler::circuit::{AdmissionResult, CircuitState, CircuitStore, ProbeClaim};

/// Shared `"provider"` string is safe: scope ids differ (normalised
/// LLM origin vs literal `"github"`), so rows never collide.
pub const LLM_PROVIDER_SCOPE: &str = "provider";

/// Forced-probe mark lifetime; older marks count as abandoned (e.g.
/// daemon restart mid-probe). PROVISIONAL: 2× the 3600s worker timeout.
pub const PROBE_PENDING_SECONDS: i64 = 7200;

/// Consecutive failed probes while Open after which [`admit`]
/// returns [`LlmAdmission::Exhausted`]. Count is
/// `consecutive_failures - failure_threshold`; any success resets it.
pub const MAX_DEGRADED_PROBE_FAILURES: u32 = 3;

/// Normalised origin for keying; `None` skips the gate.
#[doc(hidden)]
pub fn scope_id_for(base_url: Option<&str>) -> Option<String> {
    base_url.and_then(capabilities::normalise_origin)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LlmAdmission {
    /// Proceed. For probes, record the outcome via the probe
    /// path, not the ordinary failure counter.
    Go { probing: bool },
    /// Circuit open (or a forced probe already in flight); do
    /// not launch.
    Skip {
        retry_after: i64,
        probe_in_flight: bool,
    },
    /// Consecutive probes exhausted: do not launch or requeue;
    /// sweep to NeedsAttention. `retry_after` is the remaining
    /// window before a discovery re-probe is admitted.
    Exhausted {
        retry_after: i64,
        consecutive_failures: u32,
        last_failure_at: Option<i64>,
        opened_at: Option<i64>,
    },
}

/// Admitted origin plus probe flag for recording the claim
/// outcome; `None` at the seam (tests) skips recording.
///
/// A probing binding releases `last_probe_at` on drop unless
/// [`Self::disarm`] ran after `observe_success` / `observe_failure`.
#[derive(Debug)]
pub struct LlmProbeBinding {
    pub store: Arc<Mutex<CircuitStore>>,
    pub origin: String,
    pub probing: bool,
    probe_at: Option<i64>,
    disarmed: AtomicBool,
}

impl LlmProbeBinding {
    /// `probe_at` is the timestamp this caller stamped. `None` means
    /// this caller did not stamp (Closed/missing win, or not probing)
    /// and Drop must not clear anyone else's mark.
    pub fn new(store: Arc<Mutex<CircuitStore>>, origin: String, probe_at: Option<i64>) -> Self {
        Self {
            store,
            origin,
            probing: probe_at.is_some(),
            probe_at,
            disarmed: AtomicBool::new(false),
        }
    }

    /// Keep `last_probe_at` after a recorded probe outcome.
    pub fn disarm(&self) {
        self.disarmed.store(true, Ordering::Release);
    }
}

impl Drop for LlmProbeBinding {
    fn drop(&mut self) {
        if !self.probing || self.disarmed.load(Ordering::Acquire) {
            return;
        }
        let store = match self.store.lock() {
            Ok(guard) => guard,
            Err(err) => {
                tracing::warn!(
                    target: "caduceus",
                    event = "llm_circuit_lock_poisoned",
                    origin = %self.origin,
                    error = %err,
                    "LLM probe mark not released; store mutex poisoned"
                );
                return;
            }
        };
        let Some(expected) = self.probe_at else {
            return;
        };
        if let Err(err) = release_probe(&store, &self.origin, expected) {
            tracing::warn!(
                target: "caduceus",
                event = "llm_circuit_probe_release_failed",
                origin = %self.origin,
                error = %err,
                "LLM probe mark not released after pre-outcome exit"
            );
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LlmObserveOutcome {
    pub first_failure: bool,
    pub just_opened: bool,
    pub consecutive_failures: u32,
}

/// Admission with single-flight forced probes. Callers hold
/// the store lock so mark-then-admit is atomic.
pub fn admit(
    store: &CircuitStore,
    clock: &dyn Clock,
    origin: &str,
) -> CaduceusResult<LlmAdmission> {
    admit_inner(store, clock, origin, true)
}

/// Same decision as [`admit`], but leaves both the forced-probe
/// mark and any half-open `last_probe_at` unstamped so the caller
/// can claim them only after every other gate (repo/provider
/// circuits, pool) has passed.
pub fn admit_deferring_forced_probe_mark(
    store: &CircuitStore,
    clock: &dyn Clock,
    origin: &str,
) -> CaduceusResult<LlmAdmission> {
    admit_inner(store, clock, origin, false)
}

/// Stamp the forced-probe mark after dispatch gates pass. A lost
/// claim means another caller already holds a fresh mark.
pub fn claim_forced_probe(
    store: &CircuitStore,
    clock: &dyn Clock,
    origin: &str,
) -> CaduceusResult<ProbeClaim> {
    store.try_claim_forced_probe(LLM_PROVIDER_SCOPE, origin, clock, PROBE_PENDING_SECONDS)
}

/// Claim the LLM probe slot after pool admission. Forced probes
/// (max-degraded Open) stamp `last_probe_at` and leave the row
/// Open; ordinary half-open probes transition Open → HalfOpen or
/// restamp a stale HalfOpen mark. Closed / missing rows win
/// without stamping.
pub fn claim_probe_slot(
    store: &CircuitStore,
    clock: &dyn Clock,
    origin: &str,
) -> CaduceusResult<ProbeClaim> {
    let Some(row) = store.get_record(LLM_PROVIDER_SCOPE, origin)? else {
        return Ok(ProbeClaim {
            won: true,
            stamped_at: None,
        });
    };
    match row.state {
        CircuitState::Closed => Ok(ProbeClaim {
            won: true,
            stamped_at: None,
        }),
        CircuitState::Open => {
            let now = clock.now_unix();
            let opened_at = row.opened_at.unwrap_or(now);
            let max_degraded = store.config().max_degraded_seconds as i64;
            if now >= opened_at + max_degraded {
                claim_forced_probe(store, clock, origin)
            } else {
                store.try_claim_half_open_probe(LLM_PROVIDER_SCOPE, origin, clock)
            }
        }
        CircuitState::HalfOpen => {
            store.try_claim_half_open_probe(LLM_PROVIDER_SCOPE, origin, clock)
        }
    }
}

fn admit_inner(
    store: &CircuitStore,
    clock: &dyn Clock,
    origin: &str,
    mark_forced: bool,
) -> CaduceusResult<LlmAdmission> {
    let prior = store.get_record(LLM_PROVIDER_SCOPE, origin)?;
    if let Some(record) = &prior {
        if record.state == CircuitState::Open {
            let now = clock.now_unix();
            let exhausted_floor = store.config().failure_threshold + MAX_DEGRADED_PROBE_FAILURES;
            if record.consecutive_failures >= exhausted_floor {
                // Exhausted: sweep, unless the probe mark aged
                // out — then fall through so one discovery probe
                // runs. A fresh mark blocks a second probe.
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
                // Mark after opening with no outcome since (an
                // outcome refreshes `opened_at` or clears it): a
                // probe is in flight while the mark is fresh.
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
    let admission = if mark_forced {
        store.try_admit(LLM_PROVIDER_SCOPE, origin, clock)?
    } else {
        store.peek_admit(LLM_PROVIDER_SCOPE, origin, clock)?
    };
    match admission {
        AdmissionResult::CircuitOpen {
            retry_after,
            probe_in_flight,
        } => Ok(LlmAdmission::Skip {
            retry_after,
            probe_in_flight,
        }),
        AdmissionResult::NoCircuit => Ok(LlmAdmission::Go { probing: false }),
        AdmissionResult::MaxDegradedAgeExceeded => {
            if mark_forced
                && !store
                    .try_claim_forced_probe(
                        LLM_PROVIDER_SCOPE,
                        origin,
                        clock,
                        PROBE_PENDING_SECONDS,
                    )?
                    .won
            {
                return Ok(LlmAdmission::Skip {
                    retry_after: PROBE_PENDING_SECONDS,
                    probe_in_flight: true,
                });
            }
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

/// Clear a failure streak after success. No row (or an already
/// healthy row) is a no-op, so healthy claims skip the write.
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

/// Release a claimed probe mark without recording an outcome.
pub fn release_probe(
    store: &CircuitStore,
    origin: &str,
    expected_probe_at: i64,
) -> CaduceusResult<()> {
    store.release_probe(LLM_PROVIDER_SCOPE, origin, expected_probe_at)
}

/// Record a failure: probes reopen, ordinary failures count
/// toward the threshold. Every probe outcome emits an audit
/// event, including Open→Open, so a dead endpoint cannot
/// cycle invisibly at max-degraded age.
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
    // Auditable on every probe outcome; ordinary failures only
    // on the Closed→Open edge.
    if just_opened || probing {
        record_circuit_transition(LLM_PROVIDER_SCOPE, origin, &from, &record.state, clock);
    }

    Ok(LlmObserveOutcome {
        first_failure: prior_failures == 0 && !probing,
        just_opened,
        consecutive_failures: record.consecutive_failures,
    })
}

/// Stage delay indexed from threshold crossing (first failure
/// at/after threshold is stage 0, clamped at the last), never
/// from the first failure. `None` below threshold or with no
/// stages. Not yet wired into the requeue delay.
#[doc(hidden)]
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
