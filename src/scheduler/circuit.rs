//! SQLite-backed circuit breaker that gates worker dispatch per
//! provider and per repository.
//!
//! Infrastructure failures (transport, API 5xx, pool saturation,
//! token resolution, etc.) drive circuit state transitions
//! independently of worker-attempt failures. The circuit is
//! persisted in the same SQLite store as the rest of the daemon
//! state, so it survives restarts.
//!
//! # Circuit states
//!
//! * **Closed** — normal operation. Failures increment a counter;
//!   at the threshold the circuit transitions to Open.
//! * **Open** — the circuit is rejecting admissions. After a
//!   configurable open interval it transitions to HalfOpen for a
//!   single probe.
//! * **HalfOpen** — exactly one probe admission is permitted. The
//!   probe stays in flight until `record_probe_result` or until
//!   [`HALF_OPEN_PROBE_SECONDS`] elapses (crash/abandon recovery).
//!   If the probe succeeds the circuit resets to Closed; if it
//!   fails the circuit returns to Open.
//!
//! # Backoff
//!
//! `CircuitConfig::backoff_seconds` is carried from
//! `circuit_backoff_seconds` but reserved: no admission path
//! indexes it. Retry timing is `open_interval_seconds` alone;
//! the configuration page lists the key as parsed-but-unused.

use std::str::FromStr;

use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};

use crate::daemon::orchestration::Clock;
use crate::infra::error::{CaduceusError, CaduceusResult};

/// Seconds a half-open probe mark occupies the single-flight slot.
/// 2× the default 3600s run timeout so a live probe cannot be
/// restamped, while a crashed probe re-arms.
pub const HALF_OPEN_PROBE_SECONDS: i64 = 7200;

/// Outcome of a probe-slot claim. `stamped_at` is the exact
/// `last_probe_at` this claim wrote; `None` on a Closed/missing
/// no-op win, so callers do not release a mark they never wrote.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProbeClaim {
    pub won: bool,
    pub stamped_at: Option<i64>,
}

impl ProbeClaim {
    fn lost() -> Self {
        Self {
            won: false,
            stamped_at: None,
        }
    }

    fn unstamped_win() -> Self {
        Self {
            won: true,
            stamped_at: None,
        }
    }

    fn stamped(now: i64) -> Self {
        Self {
            won: true,
            stamped_at: Some(now),
        }
    }
}

/// The state of a single circuit breaker.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CircuitState {
    /// Normal operation — failures are counted.
    Closed,
    /// Rejecting admissions — the circuit is open.
    Open,
    /// A single probe is permitted.
    HalfOpen,
}

impl CircuitState {
    /// Canonical string representation for the database.
    pub fn as_str(&self) -> &'static str {
        match self {
            CircuitState::Closed => "closed",
            CircuitState::Open => "open",
            CircuitState::HalfOpen => "half_open",
        }
    }
}

impl std::fmt::Display for CircuitState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for CircuitState {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "closed" => Ok(CircuitState::Closed),
            "open" => Ok(CircuitState::Open),
            "half_open" => Ok(CircuitState::HalfOpen),
            other => Err(format!("unknown circuit state: {other}")),
        }
    }
}

/// The scope of a circuit breaker — either a provider or a
/// repository.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CircuitScope {
    /// Provider-level circuit (e.g. "github").
    Provider,
    /// Repository-level circuit (e.g. "owner/repo").
    Repository,
}

impl CircuitScope {
    pub fn as_str(&self) -> &'static str {
        match self {
            CircuitScope::Provider => "provider",
            CircuitScope::Repository => "repository",
        }
    }
}

impl std::fmt::Display for CircuitScope {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for CircuitScope {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "provider" => Ok(CircuitScope::Provider),
            "repository" => Ok(CircuitScope::Repository),
            other => Err(format!("unknown circuit scope: {other}")),
        }
    }
}

/// Configuration for a circuit breaker.
#[derive(Clone, Debug)]
pub struct CircuitConfig {
    /// Number of consecutive failures before the circuit opens.
    /// Default 3.
    pub failure_threshold: u32,
    /// Backoff stages in seconds. Reserved: carried from
    /// `circuit_backoff_seconds`, read by no admission path.
    /// Default [30, 120, 600].
    pub backoff_seconds: Vec<u64>,
    /// Seconds after which an open circuit transitions to half-open
    /// for a probe. Default 1800 (30 min).
    pub open_interval_seconds: u64,
    /// Maximum seconds a circuit can remain open before the work is
    /// escalated to NeedsAttention. Default 86400 (24h).
    pub max_degraded_seconds: u64,
}

impl CircuitConfig {
    /// Build a `CircuitConfig` from the fields in the daemon's
    /// [`Config`](crate::infra::config::Config).
    pub fn from_config(cfg: &crate::infra::config::Config) -> Self {
        Self {
            failure_threshold: cfg.circuit_failure_threshold,
            backoff_seconds: cfg.circuit_backoff_seconds.clone(),
            open_interval_seconds: cfg.circuit_open_interval_seconds,
            max_degraded_seconds: cfg.circuit_max_degraded_seconds,
        }
    }

    /// Test defaults.
    pub fn test_defaults() -> Self {
        Self {
            failure_threshold: 3,
            backoff_seconds: vec![30, 120, 600],
            open_interval_seconds: 1800,
            max_degraded_seconds: 86400,
        }
    }
}

/// A row from the `circuit_state` table.
#[derive(Clone, Debug)]
pub struct CircuitRecord {
    pub scope: String,
    pub scope_id: String,
    pub state: CircuitState,
    pub consecutive_failures: u32,
    pub last_failure_at: Option<i64>,
    pub opened_at: Option<i64>,
    pub last_probe_at: Option<i64>,
}

/// The outcome of a [`CircuitStore::try_admit`] call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AdmissionResult {
    /// Admission is permitted — the circuit is closed or a probe
    /// is being admitted.
    Admitted,
    /// The circuit is open. `retry_after` seconds must elapse
    /// before the next attempt. `probe_in_flight` is true when a
    /// half-open probe is already in progress.
    CircuitOpen {
        retry_after: i64,
        probe_in_flight: bool,
    },
    /// The circuit has been open longer than `max_degraded_seconds`.
    /// The work must transition to NeedsAttention.
    MaxDegradedAgeExceeded,
    /// No circuit record exists for this scope/scope_id — this is
    /// the first visit, implicitly closed.
    NoCircuit,
}

/// A circuit that has been open longer than the max degraded age.
#[derive(Clone, Debug)]
pub struct ExhaustedEntry {
    pub scope: String,
    pub scope_id: String,
    pub consecutive_failures: u32,
    pub last_failure_at: Option<i64>,
    pub opened_at: Option<i64>,
}

/// SQLite-backed circuit breaker store.
///
/// Wraps a [`rusqlite::Connection`] and a [`CircuitConfig`]. All
/// mutations use atomic SQLite transactions so concurrent ticks
/// are serialised naturally.
pub struct CircuitStore {
    conn: rusqlite::Connection,
    config: CircuitConfig,
}

impl std::fmt::Debug for CircuitStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CircuitStore")
            .field("config", &self.config)
            .finish()
    }
}

impl CircuitStore {
    /// Open a circuit store on the given connection with the given
    /// config. The caller is responsible for ensuring the
    /// `circuit_state` table exists.
    pub fn new(conn: rusqlite::Connection, config: CircuitConfig) -> Self {
        Self { conn, config }
    }

    /// The store's breaker configuration.
    pub fn config(&self) -> &CircuitConfig {
        &self.config
    }

    /// Stamp `last_probe_at` on an existing row without changing
    /// its state. Backs the LLM circuit's single-flight
    /// forced-probe marking: at max-degraded age
    /// `try_admit` returns `MaxDegradedAgeExceeded` with no state
    /// write, so the first admitted forced probe persists this
    /// mark and later admissions observe it and block until an
    /// outcome lands. The caller owns the pending policy (which
    /// mark ages count as in-flight).
    #[doc(hidden)]
    pub fn mark_forced_probe(
        &self,
        scope: &str,
        scope_id: &str,
        clock: &dyn Clock,
    ) -> CaduceusResult<()> {
        let now = clock.now_unix();
        self.conn
            .execute(
                "UPDATE circuit_state SET last_probe_at = ?1 WHERE scope = ?2 AND scope_id = ?3",
                params![now, scope, scope_id],
            )
            .map_err(|e| CaduceusError::Other(format!("circuit forced-probe mark: {e}")))?;
        Ok(())
    }

    /// Claim the forced-probe slot only on an Open row with no fresh
    /// mark in flight. Closed / missing / HalfOpen rows stamp nothing.
    /// A mark at or before `opened_at` is already settled (failed
    /// probe outcome) and does not block a later claim.
    pub fn try_claim_forced_probe(
        &self,
        scope: &str,
        scope_id: &str,
        clock: &dyn Clock,
        pending_seconds: i64,
    ) -> CaduceusResult<ProbeClaim> {
        let now = clock.now_unix();
        let stale_before = now.saturating_sub(pending_seconds);
        let affected = self
            .conn
            .execute(
                "UPDATE circuit_state SET last_probe_at = ?1
                 WHERE scope = ?2 AND scope_id = ?3
                   AND state = 'open'
                   AND (last_probe_at IS NULL
                        OR last_probe_at <= ?4
                        OR (opened_at IS NOT NULL AND last_probe_at <= opened_at))",
                params![now, scope, scope_id, stale_before],
            )
            .map_err(|e| CaduceusError::Other(format!("circuit forced-probe claim: {e}")))?;
        if affected == 1 {
            Ok(ProbeClaim::stamped(now))
        } else {
            Ok(ProbeClaim::lost())
        }
    }

    /// Clear `last_probe_at` without changing `state`. Used when a
    /// claimed probe exits before any provider/LLM outcome is
    /// recorded, so the 7200s slot is not stranded.
    pub fn release_probe(
        &self,
        scope: &str,
        scope_id: &str,
        expected_probe_at: i64,
    ) -> CaduceusResult<()> {
        self.conn
            .execute(
                "UPDATE circuit_state SET last_probe_at = NULL
                 WHERE scope = ?1 AND scope_id = ?2 AND last_probe_at = ?3",
                params![scope, scope_id, expected_probe_at],
            )
            .map_err(|e| CaduceusError::Other(format!("circuit probe release: {e}")))?;
        Ok(())
    }

    /// Record an infrastructure failure for the given scope and
    /// scope_id. Returns the updated [`CircuitRecord`].
    ///
    /// If `consecutive_failures` reaches the threshold, the circuit
    /// transitions to Open and `opened_at` is recorded.
    pub fn record_failure(
        &self,
        scope: &str,
        scope_id: &str,
        clock: &dyn Clock,
    ) -> CaduceusResult<CircuitRecord> {
        let now = clock.now_unix();
        let threshold = self.config.failure_threshold as i64;

        let tx = self
            .conn
            .unchecked_transaction()
            .map_err(|e| CaduceusError::Other(format!("circuit tx start: {e}")))?;

        // Upsert: increment consecutive_failures, set last_failure_at.
        tx.execute(
            "INSERT INTO circuit_state (scope, scope_id, state, consecutive_failures, last_failure_at)
             VALUES (?1, ?2, 'closed', 1, ?3)
             ON CONFLICT(scope, scope_id) DO UPDATE SET
               consecutive_failures = consecutive_failures + 1,
               last_failure_at = ?3",
            params![scope, scope_id, now],
        )
        .map_err(|e| CaduceusError::Other(format!("circuit upsert failure: {e}")))?;

        // Read back the current state.
        let record = Self::require_record(&tx, scope, scope_id)?;

        // HalfOpen probe failure re-opens immediately. Closed rows
        // open only once the consecutive-failure threshold is met.
        if record.state == CircuitState::HalfOpen
            || (record.consecutive_failures as i64 >= threshold
                && record.state == CircuitState::Closed)
        {
            tx.execute(
                "UPDATE circuit_state SET state = 'open', opened_at = ?1, last_probe_at = NULL
                 WHERE scope = ?2 AND scope_id = ?3",
                params![now, scope, scope_id],
            )
            .map_err(|e| CaduceusError::Other(format!("circuit open transition: {e}")))?;
        }

        tx.commit()
            .map_err(|e| CaduceusError::Other(format!("circuit tx commit: {e}")))?;

        Self::require_record(&self.conn, scope, scope_id)
    }

    /// Try to admit an entry for the given scope and scope_id.
    ///
    /// Returns [`AdmissionResult::Admitted`] when the circuit is
    /// closed, or when a half-open probe is being admitted. Returns
    /// [`AdmissionResult::CircuitOpen`] when the circuit is open
    /// and the open interval has not elapsed. Returns
    /// [`AdmissionResult::MaxDegradedAgeExceeded`] when the circuit
    /// has been open longer than the max degraded age.
    pub fn try_admit(
        &self,
        scope: &str,
        scope_id: &str,
        clock: &dyn Clock,
    ) -> CaduceusResult<AdmissionResult> {
        let now = clock.now_unix();
        let tx = rusqlite::Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)
            .map_err(|e| CaduceusError::Other(format!("circuit tx start: {e}")))?;

        let Some(record) = Self::read_record(&tx, scope, scope_id)? else {
            tx.commit()
                .map_err(|e| CaduceusError::Other(format!("circuit tx commit: {e}")))?;
            return Ok(AdmissionResult::NoCircuit);
        };

        let result = match record.state {
            CircuitState::Closed => AdmissionResult::Admitted,
            CircuitState::Open => {
                let opened_at = record.opened_at.unwrap_or(now);
                let open_interval = self.config.open_interval_seconds as i64;
                let max_degraded = self.config.max_degraded_seconds as i64;

                if now >= opened_at + max_degraded {
                    AdmissionResult::MaxDegradedAgeExceeded
                } else if now >= opened_at + open_interval {
                    let affected = tx
                        .execute(
                            "UPDATE circuit_state SET state = 'half_open', last_probe_at = ?1
                             WHERE scope = ?2 AND scope_id = ?3 AND state = 'open'",
                            params![now, scope, scope_id],
                        )
                        .map_err(|e| {
                            CaduceusError::Other(format!("circuit half-open transition: {e}"))
                        })?;
                    if affected == 1 {
                        AdmissionResult::Admitted
                    } else {
                        Self::lost_probe_race(&tx, scope, scope_id, now)?
                    }
                } else {
                    AdmissionResult::CircuitOpen {
                        retry_after: opened_at + open_interval - now,
                        probe_in_flight: false,
                    }
                }
            }
            CircuitState::HalfOpen => {
                if let Some(last_probe) = record.last_probe_at {
                    let elapsed = now - last_probe;
                    if elapsed < HALF_OPEN_PROBE_SECONDS {
                        AdmissionResult::CircuitOpen {
                            retry_after: HALF_OPEN_PROBE_SECONDS - elapsed,
                            probe_in_flight: true,
                        }
                    } else {
                        Self::claim_half_open_probe(&tx, scope, scope_id, now)?
                    }
                } else {
                    Self::claim_half_open_probe(&tx, scope, scope_id, now)?
                }
            }
        };

        tx.commit()
            .map_err(|e| CaduceusError::Other(format!("circuit tx commit: {e}")))?;
        Ok(result)
    }

    /// Same decision as [`Self::try_admit`], but never writes
    /// `Open -> HalfOpen` or a stale `HalfOpen` `last_probe_at`.
    /// Callers claim the probe slot only after later gates (pool
    /// admission) succeed.
    pub fn peek_admit(
        &self,
        scope: &str,
        scope_id: &str,
        clock: &dyn Clock,
    ) -> CaduceusResult<AdmissionResult> {
        let now = clock.now_unix();
        let Some(record) = Self::read_record(&self.conn, scope, scope_id)? else {
            return Ok(AdmissionResult::NoCircuit);
        };

        Ok(match record.state {
            CircuitState::Closed => AdmissionResult::Admitted,
            CircuitState::Open => {
                let opened_at = record.opened_at.unwrap_or(now);
                let open_interval = self.config.open_interval_seconds as i64;
                let max_degraded = self.config.max_degraded_seconds as i64;

                if now >= opened_at + max_degraded {
                    AdmissionResult::MaxDegradedAgeExceeded
                } else if now >= opened_at + open_interval {
                    AdmissionResult::Admitted
                } else {
                    AdmissionResult::CircuitOpen {
                        retry_after: opened_at + open_interval - now,
                        probe_in_flight: false,
                    }
                }
            }
            CircuitState::HalfOpen => {
                if let Some(last_probe) = record.last_probe_at {
                    let elapsed = now - last_probe;
                    if elapsed < HALF_OPEN_PROBE_SECONDS {
                        AdmissionResult::CircuitOpen {
                            retry_after: HALF_OPEN_PROBE_SECONDS - elapsed,
                            probe_in_flight: true,
                        }
                    } else {
                        AdmissionResult::Admitted
                    }
                } else {
                    AdmissionResult::Admitted
                }
            }
        })
    }

    /// Atomically claim a half-open probe slot in `BEGIN IMMEDIATE`.
    /// Closed / missing rows are a no-op win so ordinary admissions
    /// need no claim. Max-degraded Open rows stay unclaimed here;
    /// forced probes use [`Self::try_claim_forced_probe`].
    pub fn try_claim_half_open_probe(
        &self,
        scope: &str,
        scope_id: &str,
        clock: &dyn Clock,
    ) -> CaduceusResult<ProbeClaim> {
        let now = clock.now_unix();
        let tx = rusqlite::Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)
            .map_err(|e| CaduceusError::Other(format!("circuit tx start: {e}")))?;

        let Some(record) = Self::read_record(&tx, scope, scope_id)? else {
            tx.commit()
                .map_err(|e| CaduceusError::Other(format!("circuit tx commit: {e}")))?;
            return Ok(ProbeClaim::unstamped_win());
        };

        let claim = match record.state {
            CircuitState::Closed => ProbeClaim::unstamped_win(),
            CircuitState::Open => {
                let opened_at = record.opened_at.unwrap_or(now);
                let open_interval = self.config.open_interval_seconds as i64;
                let max_degraded = self.config.max_degraded_seconds as i64;
                if now >= opened_at + max_degraded || now < opened_at + open_interval {
                    ProbeClaim::lost()
                } else {
                    let affected = tx
                        .execute(
                            "UPDATE circuit_state SET state = 'half_open', last_probe_at = ?1
                             WHERE scope = ?2 AND scope_id = ?3 AND state = 'open'",
                            params![now, scope, scope_id],
                        )
                        .map_err(|e| {
                            CaduceusError::Other(format!("circuit half-open claim: {e}"))
                        })?;
                    if affected == 1 {
                        ProbeClaim::stamped(now)
                    } else {
                        ProbeClaim::lost()
                    }
                }
            }
            CircuitState::HalfOpen => {
                let stale_before = now.saturating_sub(HALF_OPEN_PROBE_SECONDS);
                let affected = tx
                    .execute(
                        "UPDATE circuit_state SET last_probe_at = ?1
                         WHERE scope = ?2 AND scope_id = ?3 AND state = 'half_open'
                           AND (last_probe_at IS NULL OR last_probe_at <= ?4)",
                        params![now, scope, scope_id, stale_before],
                    )
                    .map_err(|e| CaduceusError::Other(format!("circuit probe claim: {e}")))?;
                if affected == 1 {
                    ProbeClaim::stamped(now)
                } else {
                    ProbeClaim::lost()
                }
            }
        };

        tx.commit()
            .map_err(|e| CaduceusError::Other(format!("circuit tx commit: {e}")))?;
        Ok(claim)
    }

    fn claim_half_open_probe(
        tx: &rusqlite::Transaction<'_>,
        scope: &str,
        scope_id: &str,
        now: i64,
    ) -> CaduceusResult<AdmissionResult> {
        let stale_before = now.saturating_sub(HALF_OPEN_PROBE_SECONDS);
        let affected = tx
            .execute(
                "UPDATE circuit_state SET last_probe_at = ?1
                 WHERE scope = ?2 AND scope_id = ?3 AND state = 'half_open'
                   AND (last_probe_at IS NULL OR last_probe_at <= ?4)",
                params![now, scope, scope_id, stale_before],
            )
            .map_err(|e| CaduceusError::Other(format!("circuit probe mark: {e}")))?;
        if affected == 1 {
            Ok(AdmissionResult::Admitted)
        } else {
            Self::lost_probe_race(tx, scope, scope_id, now)
        }
    }

    fn lost_probe_race(
        tx: &rusqlite::Transaction<'_>,
        scope: &str,
        scope_id: &str,
        now: i64,
    ) -> CaduceusResult<AdmissionResult> {
        match Self::read_record(tx, scope, scope_id)? {
            Some(record) if record.state == CircuitState::Closed => Ok(AdmissionResult::Admitted),
            Some(record) => {
                let retry_after = record
                    .last_probe_at
                    .map(|marked| (HALF_OPEN_PROBE_SECONDS - (now - marked)).max(0))
                    .unwrap_or(HALF_OPEN_PROBE_SECONDS);
                Ok(AdmissionResult::CircuitOpen {
                    retry_after,
                    probe_in_flight: record.state == CircuitState::HalfOpen,
                })
            }
            None => Ok(AdmissionResult::NoCircuit),
        }
    }

    /// Record the result of a probe.
    ///
    /// If `success` is true, the circuit resets to Closed with
    /// `consecutive_failures = 0`. If `success` is false, the
    /// circuit returns to Open with `opened_at` updated.
    pub fn record_probe_result(
        &self,
        scope: &str,
        scope_id: &str,
        success: bool,
        clock: &dyn Clock,
    ) -> CaduceusResult<()> {
        let now = clock.now_unix();

        let tx = self
            .conn
            .unchecked_transaction()
            .map_err(|e| CaduceusError::Other(format!("circuit tx start: {e}")))?;

        if success {
            tx.execute(
                "UPDATE circuit_state SET state = 'closed', consecutive_failures = 0,
                 opened_at = NULL, last_probe_at = NULL, last_failure_at = NULL
                 WHERE scope = ?1 AND scope_id = ?2",
                params![scope, scope_id],
            )
            .map_err(|e| CaduceusError::Other(format!("circuit probe success: {e}")))?;
        } else {
            tx.execute(
                "UPDATE circuit_state SET state = 'open', opened_at = ?1,
                 consecutive_failures = consecutive_failures + 1, last_failure_at = ?1
                 WHERE scope = ?2 AND scope_id = ?3",
                params![now, scope, scope_id],
            )
            .map_err(|e| CaduceusError::Other(format!("circuit probe failure: {e}")))?;
        }

        tx.commit()
            .map_err(|e| CaduceusError::Other(format!("circuit tx commit: {e}")))?;

        Ok(())
    }

    /// Find all circuits that have been open longer than the max
    /// degraded age. Returns a list of [`ExhaustedEntry`] values.
    #[doc(hidden)]
    pub fn exhausted_to_needs_attention(
        &self,
        clock: &dyn Clock,
    ) -> CaduceusResult<Vec<ExhaustedEntry>> {
        let now = clock.now_unix();
        let max_age = self.config.max_degraded_seconds as i64;

        let mut stmt = self
            .conn
            .prepare(
                "SELECT scope, scope_id, consecutive_failures, last_failure_at, opened_at
                 FROM circuit_state
                 WHERE opened_at IS NOT NULL AND opened_at + ?1 <= ?2",
            )
            .map_err(|e| CaduceusError::Other(format!("circuit exhausted query: {e}")))?;

        let rows = stmt
            .query_map(params![max_age, now], |row| {
                Ok(ExhaustedEntry {
                    scope: row.get(0)?,
                    scope_id: row.get(1)?,
                    consecutive_failures: row.get(2)?,
                    last_failure_at: row.get(3)?,
                    opened_at: row.get(4)?,
                })
            })
            .map_err(|e| CaduceusError::Other(format!("circuit exhausted map: {e}")))?;

        let mut entries = Vec::new();
        for row in rows {
            entries.push(
                row.map_err(|e| CaduceusError::Other(format!("circuit exhausted row: {e}")))?,
            );
        }

        Ok(entries)
    }

    /// Look up a single circuit record. Missing rows are `Ok(None)`;
    /// unreadable or corrupt rows fail closed.
    pub fn get_record(&self, scope: &str, scope_id: &str) -> CaduceusResult<Option<CircuitRecord>> {
        Self::read_record(&self.conn, scope, scope_id)
    }

    /// Borrow the underlying connection (for testing).
    pub fn conn(&self) -> &rusqlite::Connection {
        &self.conn
    }

    fn require_record(
        conn: &Connection,
        scope: &str,
        scope_id: &str,
    ) -> CaduceusResult<CircuitRecord> {
        Self::read_record(conn, scope, scope_id)?.ok_or_else(|| {
            CaduceusError::Other(format!(
                "circuit row missing after write for {scope}:{scope_id}"
            ))
        })
    }

    fn read_record(
        conn: &Connection,
        scope: &str,
        scope_id: &str,
    ) -> CaduceusResult<Option<CircuitRecord>> {
        let result = conn
            .query_row(
                "SELECT scope, scope_id, state, consecutive_failures,
                        last_failure_at, opened_at, last_probe_at
                 FROM circuit_state
                 WHERE scope = ?1 AND scope_id = ?2",
                params![scope, scope_id],
                |row| {
                    let state_str: String = row.get(2)?;
                    let state: CircuitState = state_str.parse().map_err(|e: String| {
                        rusqlite::Error::ToSqlConversionFailure(Box::new(std::io::Error::other(e)))
                    })?;
                    Ok(CircuitRecord {
                        scope: row.get(0)?,
                        scope_id: row.get(1)?,
                        state,
                        consecutive_failures: row.get(3)?,
                        last_failure_at: row.get(4)?,
                        opened_at: row.get(5)?,
                        last_probe_at: row.get(6)?,
                    })
                },
            )
            .optional()
            .map_err(|e| {
                tracing::error!(
                    scope,
                    scope_id,
                    error = %e,
                    "circuit record unreadable; failing closed"
                );
                CaduceusError::Other(format!("circuit read record: {e}"))
            })?;
        Ok(result)
    }
}
