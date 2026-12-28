//! Per-repo PR-list circuit for watched repos whose pulls surface is
//! permanently unavailable (PRs feature disabled, repo gone/renamed,
//! or the token lost access).
//!
//! A `GET /repos/{owner}/{repo}/pulls` 404 for a repo whose
//! `GET /repos/{owner}/{repo}` still succeeds (or also 404s/403s) is a
//! persistent signal: retrying every tick produces unbounded WARN noise
//! and wasted API calls. Transient failures (5xx, IO, JSON
//! parse, inconclusive probes) stay on the existing per-repo
//! `failed_repos` path and never touch the circuit.
//!
//! Persistence uses the existing `circuit_state` table under the
//! isolated scope [`PR_SURFACE_SCOPE`] so these rows never collide with
//! the `repository` / `provider` dispatch circuits. Helpers here are
//! sync; callers hold `&Mutex<CircuitStore>` only around the
//! `peek_admit` / claim / `record_*` calls and drop the guard before
//! any `.await`.

use std::collections::BTreeMap;
use std::sync::Mutex;

use tracing::{debug, warn};

use crate::daemon::orchestration::Clock;
use crate::github::pr::{list_pull_requests, PullRequestDetail};
use crate::github::{Client, ACCEPT_VALUE};
use crate::infra::error::{CaduceusError, CaduceusResult};
use crate::runtime::audit::record_circuit_transition;
use crate::scheduler::circuit::{AdmissionResult, CircuitState, CircuitStore};

/// Circuit scope for PR-list surface failures. Distinct from the
/// `"repository"` dispatch scope so a PRs-disabled repo never blocks
/// issue-ticket workers for the same slug.
pub const PR_SURFACE_SCOPE: &str = "repository_pr_surface";

/// Tick-wide shared outcome of a watched-repo PR list. Discovery and
/// the rerun listener both consult this cache so a slug is listed at
/// most once per tick.
pub type PrListCache = BTreeMap<String, RepoList>;

/// Cached per-repo PR-list outcome for one tick.
#[derive(Debug, Clone)]
pub enum RepoList {
    /// Successful list (may be empty).
    Pulls(Vec<PullRequestDetail>),
    /// Circuit is open; skip HTTP and count `repos_circuit_open`.
    SkippedOpen,
    /// Transient or inconclusive failure; count `failed_repos`.
    FailedTransient,
}

/// Whether the caller may issue a PR-list request this tick.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Admission {
    /// Proceed with the list. `probing` is true when this call is a
    /// half-open (or max-degraded forced) probe: a failure must use
    /// `record_probe_result(false)`, not `record_failure`.
    /// `probe_at` is the exact `last_probe_at` this admit stamped.
    Go {
        probing: bool,
        probe_at: Option<i64>,
    },
    /// Circuit is open; skip the repo for this tick.
    Skip,
}

/// Discriminator outcome for a pulls-list 404.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnavailableReason {
    /// Repo GET returned 200: readable, but the PR surface is off.
    PrSurfaceDisabled,
    /// Repo GET returned 404 or 403: gone, renamed, or access lost.
    RepoUnreadable,
}

impl UnavailableReason {
    /// Stable structured-log reason string.
    pub fn as_str(self) -> &'static str {
        match self {
            UnavailableReason::PrSurfaceDisabled => "pr_surface_disabled",
            UnavailableReason::RepoUnreadable => "repo_unreadable",
        }
    }

    fn remediation(self) -> &'static str {
        match self {
            UnavailableReason::PrSurfaceDisabled => {
                "enable Pull Requests on the repo or remove the slug from watched_repos"
            }
            UnavailableReason::RepoUnreadable => {
                "repo gone, renamed, or token lost access; remove the slug from watched_repos or fix the token"
            }
        }
    }
}

/// Result of the one-shot `GET /repos/{slug}` discriminator probe.
#[derive(Debug)]
pub enum ProbeResult {
    /// A conclusive classification that may feed the circuit.
    Conclusive(UnavailableReason),
    /// Probe could not classify (5xx, 401, transport); leave the
    /// circuit untouched and count a transient failure.
    Inconclusive,
    /// Rate-limit observation; surface as a step-level `Err`.
    RateLimited(CaduceusError),
}

/// Outcome of recording a conclusive unavailable observation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ObserveOutcome {
    /// True when this was the first consecutive failure for the slug.
    pub first_failure: bool,
    /// True when this observation transitioned Closed → Open.
    pub just_opened: bool,
    /// Consecutive failures after the write.
    pub consecutive_failures: u32,
}

/// Lowercase the slug for the circuit `scope_id` so a case-only
/// watched_repos change shares one row.
pub fn scope_id(repo: &str) -> String {
    repo.to_ascii_lowercase()
}

/// Map a peek/claim result into an [`Admission`]. Probe release uses
/// the timestamp returned by the atomic claim, never a post-commit
/// `get_record`. `MaxDegradedAgeExceeded` is a forced probe (nothing
/// escalates that result to NeedsAttention for PR-surface rows).
pub fn admit(store: &CircuitStore, clock: &dyn Clock, repo: &str) -> CaduceusResult<Admission> {
    let id = scope_id(repo);
    match store.peek_admit(PR_SURFACE_SCOPE, &id, clock)? {
        AdmissionResult::CircuitOpen { .. } => Ok(Admission::Skip),
        AdmissionResult::NoCircuit => Ok(Admission::Go {
            probing: false,
            probe_at: None,
        }),
        AdmissionResult::MaxDegradedAgeExceeded => {
            let claim = store.try_claim_forced_probe(
                PR_SURFACE_SCOPE,
                &id,
                clock,
                crate::scheduler::circuit::HALF_OPEN_PROBE_SECONDS,
            )?;
            if claim.won {
                Ok(Admission::Go {
                    probing: claim.stamped_at.is_some(),
                    probe_at: claim.stamped_at,
                })
            } else {
                Ok(Admission::Skip)
            }
        }
        AdmissionResult::Admitted => {
            let prior_state = store.get_record(PR_SURFACE_SCOPE, &id)?.map(|r| r.state);
            if !matches!(
                prior_state,
                Some(CircuitState::Open | CircuitState::HalfOpen)
            ) {
                return Ok(Admission::Go {
                    probing: false,
                    probe_at: None,
                });
            }
            let claim = store.try_claim_half_open_probe(PR_SURFACE_SCOPE, &id, clock)?;
            if claim.won {
                Ok(Admission::Go {
                    probing: claim.stamped_at.is_some(),
                    probe_at: claim.stamped_at,
                })
            } else {
                Ok(Admission::Skip)
            }
        }
    }
}

/// Clear a partial failure streak after a successful PR list. Healthy
/// repos with no row are a no-op so every tick does not write
/// `circuit_state`.
pub fn observe_success(store: &CircuitStore, clock: &dyn Clock, repo: &str) -> CaduceusResult<()> {
    let id = scope_id(repo);
    let Some(record) = store.get_record(PR_SURFACE_SCOPE, &id)? else {
        return Ok(());
    };
    if record.state == CircuitState::Closed && record.consecutive_failures == 0 {
        return Ok(());
    }
    let from = record.state;
    store.record_probe_result(PR_SURFACE_SCOPE, &id, true, clock)?;
    if from != CircuitState::Closed {
        record_circuit_transition(PR_SURFACE_SCOPE, &id, &from, &CircuitState::Closed, clock);
    }
    Ok(())
}

/// Record a conclusive PR-surface unavailable observation.
///
/// When `probing` is true (half-open or max-degraded forced probe),
/// calls `record_probe_result(false)` so the row returns to Open with
/// a refreshed `opened_at`. Otherwise calls `record_failure`.
pub fn observe_unavailable(
    store: &CircuitStore,
    clock: &dyn Clock,
    repo: &str,
    _reason: UnavailableReason,
    probing: bool,
) -> CaduceusResult<ObserveOutcome> {
    let id = scope_id(repo);
    let prior = store.get_record(PR_SURFACE_SCOPE, &id)?;
    let from = prior
        .as_ref()
        .map(|r| r.state)
        .unwrap_or(CircuitState::Closed);
    let prior_failures = prior.as_ref().map(|r| r.consecutive_failures).unwrap_or(0);

    if probing {
        store.record_probe_result(PR_SURFACE_SCOPE, &id, false, clock)?;
    } else {
        store.record_failure(PR_SURFACE_SCOPE, &id, clock)?;
    }

    let record = store.get_record(PR_SURFACE_SCOPE, &id)?.ok_or_else(|| {
        CaduceusError::Other(format!("pr_surface: missing row after write for {id}"))
    })?;
    let just_opened = from == CircuitState::Closed && record.state == CircuitState::Open;
    if just_opened || (probing && from != CircuitState::Open && record.state == CircuitState::Open)
    {
        record_circuit_transition(PR_SURFACE_SCOPE, &id, &from, &record.state, clock);
    }

    Ok(ObserveOutcome {
        first_failure: prior_failures == 0 && !probing,
        just_opened,
        consecutive_failures: record.consecutive_failures,
    })
}

/// Emit the structured log lines for a conclusive unavailable
/// observation. Probe failures stay at `debug!`.
pub fn log_unavailable(
    repo: &str,
    reason: UnavailableReason,
    outcome: ObserveOutcome,
    probing: bool,
) {
    if probing {
        debug!(
            target: "caduceus",
            repo = repo,
            reason = reason.as_str(),
            consecutive_failures = outcome.consecutive_failures,
            remediation = reason.remediation(),
            "review PR surface probe failed; circuit remains open"
        );
        return;
    }
    if outcome.first_failure {
        warn!(
            target: "caduceus",
            repo = repo,
            reason = reason.as_str(),
            consecutive_failures = outcome.consecutive_failures,
            remediation = reason.remediation(),
            "review PR list returned 404; classifying repo surface"
        );
    } else {
        debug!(
            target: "caduceus",
            repo = repo,
            reason = reason.as_str(),
            consecutive_failures = outcome.consecutive_failures,
            remediation = reason.remediation(),
            "review PR list returned 404; consecutive failure"
        );
    }
    if outcome.just_opened {
        warn!(
            target: "caduceus",
            repo = repo,
            reason = reason.as_str(),
            consecutive_failures = outcome.consecutive_failures,
            remediation = reason.remediation(),
            "review PR surface unavailable; excluding repo from PR polling until re-probe"
        );
    }
}

/// One-shot discriminator: `GET /repos/{owner}/{name}` after a pulls
/// 404. Does not take the circuit store (Send-safe across `.await`).
pub async fn classify_probe(client: &Client, owner: &str, name: &str) -> ProbeResult {
    let path = format!("/repos/{owner}/{name}");
    match client.get(&path, ACCEPT_VALUE).await {
        Ok(_) => ProbeResult::Conclusive(UnavailableReason::PrSurfaceDisabled),
        Err(err @ CaduceusError::RateLimited { .. }) => ProbeResult::RateLimited(err),
        Err(CaduceusError::GitHubApi {
            status: 404 | 403, ..
        }) => ProbeResult::Conclusive(UnavailableReason::RepoUnreadable),
        Err(_) => ProbeResult::Inconclusive,
    }
}

/// Releases a probing PR-surface mark when the list call exits
/// before recording an HTTP outcome.
struct ProbeReleaseGuard<'a> {
    circuit: Option<&'a Mutex<CircuitStore>>,
    repo: &'a str,
    armed: bool,
    expected_probe_at: Option<i64>,
}

impl ProbeReleaseGuard<'_> {
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for ProbeReleaseGuard<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let Some(mutex) = self.circuit else {
            return;
        };
        let store = match mutex.lock() {
            Ok(store) => store,
            Err(_) => {
                warn!(
                    target: "caduceus",
                    repo = self.repo,
                    "pr_surface: circuit mutex poisoned; probe mark not released"
                );
                return;
            }
        };
        let Some(expected) = self.expected_probe_at else {
            return;
        };
        if let Err(err) = store.release_probe(PR_SURFACE_SCOPE, &scope_id(self.repo), expected) {
            warn!(
                target: "caduceus",
                repo = self.repo,
                error = %err,
                "pr_surface: probe mark not released after pre-outcome exit"
            );
        }
    }
}

/// Sync admit helper that locks the optional circuit mutex.
pub fn admit_locked(
    circuit: Option<&Mutex<CircuitStore>>,
    clock: &dyn Clock,
    repo: &str,
) -> CaduceusResult<Admission> {
    let Some(mutex) = circuit else {
        return Ok(Admission::Go {
            probing: false,
            probe_at: None,
        });
    };
    let store = mutex
        .lock()
        .map_err(|_| CaduceusError::Other("pr_surface: circuit mutex poisoned".into()))?;
    admit(&store, clock, repo)
}

/// Sync success observer that locks the optional circuit mutex.
pub fn observe_success_locked(
    circuit: Option<&Mutex<CircuitStore>>,
    clock: &dyn Clock,
    repo: &str,
) -> CaduceusResult<()> {
    let Some(mutex) = circuit else {
        return Ok(());
    };
    let store = mutex
        .lock()
        .map_err(|_| CaduceusError::Other("pr_surface: circuit mutex poisoned".into()))?;
    observe_success(&store, clock, repo)
}

/// Sync unavailable observer that locks the optional circuit mutex.
pub fn observe_unavailable_locked(
    circuit: Option<&Mutex<CircuitStore>>,
    clock: &dyn Clock,
    repo: &str,
    reason: UnavailableReason,
    probing: bool,
) -> CaduceusResult<ObserveOutcome> {
    let Some(mutex) = circuit else {
        // Without a circuit store, treat every conclusive 404 as a
        // transient failure (first_failure so the caller still WARNs).
        return Ok(ObserveOutcome {
            first_failure: true,
            just_opened: false,
            consecutive_failures: 1,
        });
    };
    let store = mutex
        .lock()
        .map_err(|_| CaduceusError::Other("pr_surface: circuit mutex poisoned".into()))?;
    observe_unavailable(&store, clock, repo, reason, probing)
}

/// List (or skip) pull requests for one watched repo, sharing the
/// tick-wide [`PrListCache`] so discovery and the rerun listener each
/// see the same outcome and the HTTP call happens at most once.
///
/// Returns [`RepoList`]. `Err` is reserved for step-level
/// [`CaduceusError::RateLimited`]. Logging for a conclusive 404 runs
/// only on a cache miss (first pass that touches the slug this tick).
#[allow(clippy::too_many_arguments)] // fixed list-or-skip surface
pub async fn list_or_skip(
    repo: &str,
    owner: &str,
    name: &str,
    client: &Client,
    circuit: Option<&Mutex<CircuitStore>>,
    clock: &dyn Clock,
    cache: &mut PrListCache,
    log_prefix: &str,
) -> CaduceusResult<RepoList> {
    if let Some(cached) = cache.get(repo).cloned() {
        return Ok(cached);
    }

    let admission = admit_locked(circuit, clock, repo)?;
    let (probing, expected_probe_at) = match admission {
        Admission::Skip => {
            cache.insert(repo.to_string(), RepoList::SkippedOpen);
            return Ok(RepoList::SkippedOpen);
        }
        Admission::Go { probing, probe_at } => (probing, probe_at),
    };
    let mut probe_guard = ProbeReleaseGuard {
        circuit,
        repo,
        armed: probing,
        expected_probe_at,
    };

    let list_result = list_pull_requests(client, owner, name).await;
    let outcome = match list_result {
        Ok(pulls) => {
            observe_success_locked(circuit, clock, repo)?;
            probe_guard.disarm();
            RepoList::Pulls(pulls)
        }
        Err(err @ CaduceusError::RateLimited { .. }) => return Err(err),
        Err(CaduceusError::GitHubApi { status: 404, .. }) => {
            match classify_probe(client, owner, name).await {
                ProbeResult::RateLimited(err) => return Err(err),
                ProbeResult::Inconclusive => {
                    warn!(
                        target: "caduceus",
                        repo = repo,
                        "{log_prefix}: PR list 404 with inconclusive repo probe; continuing"
                    );
                    RepoList::FailedTransient
                }
                ProbeResult::Conclusive(reason) => {
                    let observe =
                        observe_unavailable_locked(circuit, clock, repo, reason, probing)?;
                    probe_guard.disarm();
                    log_unavailable(repo, reason, observe, probing);
                    // Once the circuit is open (threshold trip or a
                    // failed re-probe), count as SkippedOpen so
                    // failed_repos stays clean. Below threshold the
                    // failure is still an active per-tick failure.
                    if observe.just_opened || probing {
                        RepoList::SkippedOpen
                    } else {
                        RepoList::FailedTransient
                    }
                }
            }
        }
        Err(err) => {
            warn!(
                target: "caduceus",
                error = %err,
                repo = repo,
                "{log_prefix}: PR list failed; continuing to next repo"
            );
            RepoList::FailedTransient
        }
    };

    cache.insert(repo.to_string(), outcome.clone());
    Ok(outcome)
}
