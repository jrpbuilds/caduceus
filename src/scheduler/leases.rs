//! Per-issue lease store with fencing tokens.
//!
//! Leases are backed by the SQLite `leases` table. Fencing tokens
//! are monotonically increasing per `issue_key` and are
//! atomically incremented via the database — the DB is the source
//! of truth across restarts.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::Utc;
use rusqlite::{params, Connection};

use crate::infra::error::{CaduceusError, CaduceusResult};

/// A per-issue lease returned by [`LeaseStore::acquire`].
#[derive(Clone, Debug)]
pub struct Lease {
    /// The issue key (owner/repo#number).
    pub issue_key: String,
    /// The worker that owns this lease.
    pub owner_id: String,
    /// Monotonically increasing fencing token.
    pub fencing_token: u64,
    /// Unix timestamp in seconds at which this lease expires.
    pub expires_at: i64,
    /// Current state of the lease.
    pub state: LeaseState,
}

/// State of a lease in the database.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LeaseState {
    /// Lease is currently held by an owner.
    Held,
    /// Lease was explicitly released via `release_definitively_dead`.
    Released,
    /// Lease expired naturally.
    Expired,
}

impl LeaseState {
    fn from_str(s: &str) -> Option<Self> {
        match s {
            "held" => Some(Self::Held),
            "released" => Some(Self::Released),
            "expired" => Some(Self::Expired),
            _ => None,
        }
    }
}

/// Per-issue lease store backed by SQLite.
#[derive(Debug)]
pub struct LeaseStore {
    conn: Connection,
}

impl LeaseStore {
    /// Open a lease store using an existing SQLite connection.
    pub fn new(conn: Connection) -> Self {
        Self { conn }
    }

    /// Open a lease store at the given state directory.
    pub fn open(state_dir: &Path) -> CaduceusResult<Self> {
        let conn = crate::state::store::open_in(state_dir)?;
        Ok(Self { conn })
    }

    /// Acquire a lease for the given issue key. If the lease does
    /// not exist or is in `released`/`expired` state, a new lease
    /// is created with fencing_token = 1. If the lease is held
    /// and not expired, returns `LeadershipContended`.
    ///
    /// The fencing token is atomically incremented in the database.
    ///
    /// Issue-key convention: worker leases are keyed per target
    /// with a synthetic `repo:` prefix to keep the row
    /// self-documenting in `sqlite3` inspection and to avoid
    /// colliding with any real issue key — reviews use
    /// `repo:<owner>/<repo>#<pr>@<head_sha>` (the canonical review
    /// queue key) and issue fixes use `repo:<owner>/<repo>#<issue>`
    /// (the canonical issue display key). The key maps 1:1 onto
    /// the in-process per-target exclusion contract, just
    /// promoted host-wide: distinct targets of one repo hold
    /// distinct leases and may overlap up to the pool's per-repo
    /// cap, while the identical revision is excluded until its
    /// lease is released or expires (fencing token increments on
    /// every takeover, stale-holder behaviour unchanged).
    pub fn acquire(
        &mut self,
        issue_key: &str,
        owner_id: &str,
        ttl: Duration,
    ) -> CaduceusResult<Lease> {
        let now = Utc::now().timestamp();
        let expires_at = now + ttl.as_secs() as i64;

        // BEGIN IMMEDIATE takes the write lock up front, so
        // the check-then-upsert below is serialised against
        // other acquirers (and `busy_timeout` applies at
        // BEGIN). A DEFERRED transaction would let two
        // acquirers both read "free" and then deadlock or
        // double-take on the read-to-write lock upgrade.
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|e| CaduceusError::LeaseStale {
                context: "acquire",
                stderr: format!("begin tx: {e}"),
            })?;

        // Check current state. Only "no row" means free: any
        // other SELECT failure (undecodable row, SQLITE_BUSY,
        // SQLITE_IOERR) fails closed here instead of falling
        // through to the upsert and stealing the lease.
        let current: Option<(String, i64, i64, String)> = match tx.query_row(
            "SELECT owner_id, fencing_token, expires_at, state FROM leases WHERE issue_key = ?1",
            params![issue_key],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, String>(3)?,
                ))
            },
        ) {
            Ok(row) => Some(row),
            Err(rusqlite::Error::QueryReturnedNoRows) => None,
            Err(e) => {
                return Err(CaduceusError::LeaseStale {
                    context: "acquire select",
                    stderr: format!("{e}"),
                });
            }
        };

        if let Some((_current_owner, _current_token, stored_expires_at, state)) = current {
            // Unknown state is corruption, not expiry: treating it
            // as free would let any acquirer steal the lease.
            let Some(state_enum) = LeaseState::from_str(&state) else {
                return Err(CaduceusError::LeaseStale {
                    context: "acquire",
                    stderr: format!("unknown lease state {state:?} for {issue_key}"),
                });
            };

            match state_enum {
                LeaseState::Held if stored_expires_at > now => {
                    // Lease is held and not expired — contention.
                    return Err(CaduceusError::LeadershipContended {
                        context: "acquire",
                        stderr: format!(
                            "lease for {issue_key} held by {_current_owner} until {stored_expires_at}"
                        ),
                    });
                }
                _ => {
                    // Lease is released, expired, or held but expired — can acquire.
                }
            }
        }

        // UPSERT: insert or update, incrementing fencing token.
        // The DO UPDATE is guarded so it can only take over a
        // released/expired row — never steal a live held lease
        // that appeared between the SELECT above and here.
        // Zero rows affected on the conflict path means the
        // guard refused: contention, reported as such.
        let affected = tx
            .execute(
                "INSERT INTO leases (issue_key, owner_id, fencing_token, expires_at, state)
                 VALUES (?1, ?2, 1, ?3, 'held')
                 ON CONFLICT(issue_key) DO UPDATE SET
                     owner_id = excluded.owner_id,
                     fencing_token = leases.fencing_token + 1,
                     expires_at = excluded.expires_at,
                     state = 'held'
                 WHERE leases.state != 'held' OR leases.expires_at <= ?4",
                params![issue_key, owner_id, expires_at, now],
            )
            .map_err(|e| CaduceusError::LeaseStale {
                context: "acquire upsert",
                stderr: format!("{e}"),
            })?;
        if affected == 0 {
            return Err(CaduceusError::LeadershipContended {
                context: "acquire",
                stderr: format!("lease for {issue_key} became held during acquire"),
            });
        }

        // Read back the new fencing token.
        let new_token: i64 = tx
            .query_row(
                "SELECT fencing_token FROM leases WHERE issue_key = ?1",
                params![issue_key],
                |row| row.get(0),
            )
            .map_err(|e| CaduceusError::LeaseStale {
                context: "acquire readback",
                stderr: format!("{e}"),
            })?;

        tx.commit().map_err(|e| CaduceusError::LeaseStale {
            context: "acquire commit",
            stderr: format!("{e}"),
        })?;

        Ok(Lease {
            issue_key: issue_key.to_string(),
            owner_id: owner_id.to_string(),
            fencing_token: new_token as u64,
            expires_at,
            state: LeaseState::Held,
        })
    }

    /// Verify that the caller's fencing token is >= the stored
    /// token for the given issue key. Returns `Ok(())` if the
    /// token is valid, or `FencingTokenRegression` if the token
    /// is stale.
    pub fn verify_fencing_token(
        &self,
        issue_key: &str,
        owner_id: &str,
        token: u64,
    ) -> CaduceusResult<()> {
        let now = Utc::now().timestamp();
        let row: Option<(String, i64, String, i64)> = match self.conn.query_row(
            "SELECT owner_id, fencing_token, state, expires_at FROM leases WHERE issue_key = ?1",
            params![issue_key],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, i64>(3)?,
                ))
            },
        ) {
            Ok(row) => Some(row),
            Err(rusqlite::Error::QueryReturnedNoRows) => None,
            Err(e) => {
                return Err(CaduceusError::LeaseStale {
                    context: "verify_fencing_token",
                    stderr: format!("{e}"),
                });
            }
        };

        match row {
            Some((stored_owner, stored_token, state, expires_at)) => {
                if stored_owner != owner_id {
                    return Err(CaduceusError::LeaseStale {
                        context: "verify_fencing_token",
                        stderr: format!(
                            "caller {owner_id} does not match lease owner {stored_owner}"
                        ),
                    });
                }
                let Some(state_enum) = LeaseState::from_str(&state) else {
                    return Err(CaduceusError::LeaseStale {
                        context: "verify_fencing_token",
                        stderr: format!("unknown lease state {state:?} for {issue_key}"),
                    });
                };
                if state_enum != LeaseState::Held {
                    return Err(CaduceusError::LeaseStale {
                        context: "verify_fencing_token",
                        stderr: format!("lease is in state {state}"),
                    });
                }
                if expires_at <= now {
                    return Err(CaduceusError::LeaseStale {
                        context: "verify_fencing_token",
                        stderr: format!("lease for {issue_key} expired at {expires_at}"),
                    });
                }
                let stored = stored_token as u64;
                if token < stored {
                    return Err(CaduceusError::FencingTokenRegression {
                        issue_key: issue_key.to_string(),
                        stale_token: token,
                        current_token: stored,
                    });
                }
                Ok(())
            }
            None => Err(CaduceusError::LeaseStale {
                context: "verify_fencing_token",
                stderr: format!("no lease found for {issue_key}"),
            }),
        }
    }

    /// Renew a lease. Only the current holder can renew. Returns
    /// `LeaseStale` if the caller is not the holder.
    pub fn renew(&mut self, issue_key: &str, owner_id: &str, ttl: Duration) -> CaduceusResult<()> {
        let now = Utc::now().timestamp();
        let expires_at = now + ttl.as_secs() as i64;
        let updated = self
            .conn
            .execute(
                "UPDATE leases SET expires_at = ?1
                 WHERE issue_key = ?2 AND owner_id = ?3 AND state = 'held' AND expires_at > ?4",
                params![expires_at, issue_key, owner_id, now],
            )
            .map_err(|e| CaduceusError::LeaseStale {
                context: "renew",
                stderr: format!("{e}"),
            })?;

        if updated == 0 {
            return Err(CaduceusError::LeaseStale {
                context: "renew",
                stderr: format!("no held lease for {issue_key} with owner {owner_id}"),
            });
        }
        Ok(())
    }

    /// Release a lease definitively. Uses compare-and-swap on the
    /// fencing token to prevent two releases from both succeeding.
    /// Returns `LeaseStale` if the token does not match.
    pub fn release_definitively_dead(
        &mut self,
        issue_key: &str,
        owner_id: &str,
        current_fencing_token: u64,
    ) -> CaduceusResult<()> {
        let updated = self
            .conn
            .execute(
                "UPDATE leases SET state = 'released' WHERE issue_key = ?1 AND owner_id = ?2 AND fencing_token = ?3",
                params![issue_key, owner_id, current_fencing_token as i64],
            )
            .map_err(|e| CaduceusError::LeaseStale {
                context: "release",
                stderr: format!("{e}"),
            })?;

        if updated == 0 {
            return Err(CaduceusError::LeaseStale {
                context: "release",
                stderr: format!("CAS failed for {issue_key} at token {current_fencing_token}"),
            });
        }
        Ok(())
    }

    /// Garbage-collect lease rows past the retention grace
    /// bound: deletes rows with `expires_at < now - grace`, in
    /// bounded batches, and returns the total number deleted.
    ///
    /// The grace must cover the longest possible `LeaseGuard`
    /// lifetime — callers pass `max(worker_lease_ttl_seconds,
    /// run_timeout_seconds)` plus a supervisor-teardown
    /// allowance (stop grace; capture/kill/rm/absent-confirm
    /// bounds, and slack), because the guard drops only when
    /// the supervising future returns, after teardown.
    /// Deletion recycles the fencing token (a fresh insert
    /// starts at 1), so with a TTL-only grace a same-owner
    /// zombie guard from a superseded incarnation could drop
    /// after recycling and CAS-release a lease it no longer
    /// owns (`owner_id` is per-process, so cross-process
    /// zombies cannot match). Guard lifetime is bounded by
    /// the worker timeout plus teardown (workers are killed
    /// then), and a row's `expires_at` is at least
    /// acquire-time + TTL, so deletion at
    /// `now > expires_at + grace` with the widened grace
    /// guarantees no live guard from that incarnation can
    /// still drop for any TTL ≥ 0. Held and
    /// unexpired rows never satisfy the predicate; `held`
    /// expired, `released`, and vestigial `expired` rows all
    /// age out under the same rule. Freed pages return to the
    /// freelist — steady-state growth stops. The tick's
    /// incremental vacuum (step 3.5i) hands freed pages back to
    /// the OS on stores retrofitted with
    /// `auto_vacuum=INCREMENTAL` (`migrate-state
    /// --rebuild-incremental-vacuum`); an operator
    /// `migrate-state --full-vacuum` reclaims the whole file
    /// immediately on any store.
    pub fn gc_expired(&mut self, now: i64, grace: Duration) -> CaduceusResult<u64> {
        const BATCH_LIMIT: i64 = 1000;
        let grace_secs = i64::try_from(grace.as_secs()).unwrap_or(i64::MAX);
        let cutoff = now.saturating_sub(grace_secs);
        let mut total: u64 = 0;
        loop {
            let deleted = self
                .conn
                .execute(
                    "DELETE FROM leases WHERE rowid IN (
                         SELECT rowid FROM leases WHERE expires_at < ?1 LIMIT ?2
                     )",
                    params![cutoff, BATCH_LIMIT],
                )
                .map_err(|e| CaduceusError::LeaseStale {
                    context: "gc_expired",
                    stderr: format!("{e}"),
                })?;
            total += deleted as u64;
            if (deleted as i64) < BATCH_LIMIT {
                break;
            }
        }
        Ok(total)
    }
}

/// RAII guard that releases a lease on drop.
///
/// The guard owns a clone of the shared `LeaseStore` mutex plus the
/// identity of the held lease (issue_key, owner_id, fencing_token).
/// On `Drop` it calls [`LeaseStore::release_definitively_dead`] with
/// the captured fencing token so two releases of the same lease
/// cannot both succeed (CAS-safe).
///
/// The mutex used here is `std::sync::Mutex` (not tokio) because
/// `Drop` is sync. Lock contention is negligible: one release per
/// worker completion, serialised only against in-process admits.
/// Cross-process contention hits the SQLite file lock, not this
/// mutex.
#[derive(Debug)]
pub struct LeaseGuard {
    store: Arc<Mutex<LeaseStore>>,
    issue_key: String,
    owner_id: String,
    fencing_token: u64,
    stop_renewal: Arc<AtomicBool>,
    renewal: Arc<Mutex<Option<tokio::task::JoinHandle<()>>>>,
}

impl LeaseGuard {
    /// Build a new guard for a freshly-acquired lease.
    pub fn new(
        store: Arc<Mutex<LeaseStore>>,
        issue_key: String,
        owner_id: String,
        fencing_token: u64,
    ) -> Self {
        Self {
            store,
            issue_key,
            owner_id,
            fencing_token,
            stop_renewal: Arc::new(AtomicBool::new(false)),
            renewal: Arc::new(Mutex::new(None)),
        }
    }

    /// Spawn the background renewal loop for this lease. A run may
    /// outlive one TTL (default run timeout exceeds the default
    /// lease TTL), so while the admission lives the loop verifies
    /// the fencing token and renews at third-TTL intervals; a
    /// failed verify/renew stops the loop (the lease is lost and
    /// the claim-before-lease ordering remains the duplicate-run
    /// guard). No-op outside a tokio runtime — production admits
    /// always run inside one.
    pub fn start_renewal(&mut self, ttl: Duration) {
        if tokio::runtime::Handle::try_current().is_err() {
            return;
        }
        let interval = (ttl / 3).max(Duration::from_millis(50));
        let store = Arc::clone(&self.store);
        let issue_key = self.issue_key.clone();
        let owner_id = self.owner_id.clone();
        let fencing_token = self.fencing_token;
        let stop = Arc::clone(&self.stop_renewal);
        let handle = tokio::spawn(async move {
            loop {
                tokio::time::sleep(interval).await;
                if stop.load(Ordering::SeqCst) {
                    break;
                }
                let outcome: CaduceusResult<()> = (|| {
                    let mut store = store.lock().expect("lease store lock");
                    store.verify_fencing_token(&issue_key, &owner_id, fencing_token)?;
                    store.renew(&issue_key, &owner_id, ttl)
                })();
                if let Err(err) = outcome {
                    if stop.load(Ordering::SeqCst) {
                        break;
                    }
                    tracing::warn!(
                        error = %err,
                        issue_key = %issue_key,
                        "lease renewal failed; host-wide exclusion for this target lapses"
                    );
                    break;
                }
            }
        });
        if let Ok(mut slot) = self.renewal.lock() {
            *slot = Some(handle);
        }
    }
}

impl Drop for LeaseGuard {
    fn drop(&mut self) {
        // Stop renewal before releasing so the loop can never
        // extend a lease this guard no longer owns.
        self.stop_renewal.store(true, Ordering::SeqCst);
        if let Ok(mut slot) = self.renewal.lock() {
            if let Some(handle) = slot.take() {
                handle.abort();
            }
        }
        // Best-effort release. A failure here (stale token because
        // a prior holder already released, or I/O error) is not
        // fatal — the lease TTL still bounds the worst-case leak.
        if let Ok(mut store) = self.store.lock() {
            let _ = store.release_definitively_dead(
                &self.issue_key,
                &self.owner_id,
                self.fencing_token,
            );
        }
    }
}
