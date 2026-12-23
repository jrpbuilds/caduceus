//! Versioned SQLite state store — the v1 runtime backend.
//!
//! Every stateful operation (metadata, checkpoints, circuit
//! breakers, review state) goes through this store. The schema is versioned
//! so the daemon can refuse an unknown schema before mutating data.
//!
//! ## Schema (v1)
//!
//! - `schema_version` — single-row version table (envelope check).
//! - `queue_entries` / `claims` — issue-queue tables, dropped
//!   in v13 (P6-3b, #958).
//! - `state_meta` — arbitrary key-value metadata (replaces
//!   `state_meta.json`).
//! - `checkpoints` — durable finalization checkpoints per run.
//! - `circuit_breakers` — per-issue failure tracking.

use std::path::Path;

use rusqlite::{params, Connection, Transaction};
use serde::{Deserialize, Serialize};

use crate::infra::error::{store_version_guidance, CaduceusError, CaduceusResult};

/// Current schema version. Bumping it is a breaking change — the
/// store refuses to open a database with a *higher* version.
///
/// ## v2
///
/// - `checkpoints` table gains `operation_id TEXT` and
///   `remote_marker TEXT` columns for durable operation IDs and
///   remote reconciliation markers. Existing rows get NULL.
///
/// ## v3
///
/// - `leases` table for per-issue fenced leases with fencing
///   tokens, owner tracking, and expiry.
///
/// ## v4
///
/// - `circuit_state` table replaces dead `circuit_breakers` table.
///   Keyed by `(scope, scope_id)` for per-provider and
///   per-repository circuit state.
///
/// ## v5
///
/// - `oci_runs` table for per-container lifecycle state tracking.
///   Keyed by `run_id` with indices on `container_id`, `daemon_id`,
///   and `state`.
///
/// ## v6
///
/// - `queue_entries` gains `blocked_source TEXT` and
///   `blocked_recovery_hint TEXT` columns for terminal refuse-to-
///   operate metadata. Existing rows get NULL defaults.
///
/// ## v7
///
/// - OCI run identity and installation attribution are now part of the
///   supported state contract. There is intentionally no v6 -> v7
///   migration: v6 state must be reinitialised rather than being read
///   with different lifecycle semantics.
///
/// ## v8
///
/// - The review-era structures activate atomically with: three
///   new tables created via `SCHEMA_SQL` — `review_queue_entries`
///   (sibling review queue keyed by the canonical `ReviewTarget`
///   queue key), `review_state` (per-`(repo, pr)` current pointer
///   with the monotonic `review_generation`), and `review_history`
///   (append-only, identity = `review_run_id`; the
///   `(repo, pr, head_sha)` tuple is deliberately NOT unique) — plus
///   their lookup indexes. The v7→v8 migration step is structural
///   only (`m_v2_v3` precedent): no pre-v8 review data can exist.
///   The JSON-side counterpart of this activation is the
///   `state.json` envelope bump to `QUEUE_FILE_VERSION = 2` (with an
///   in-place accept-and-upgrade of v1 files) plus three new v1-born
///   review sidecar files (`review_queue.json`, `review_state.json`,
///   `review_history.json`); see `crate::state::review`.
///
/// ## v9
///
/// - `review_queue_entries` gains `blocked_source` and
///   `blocked_recovery_hint`: Terminal-block metadata for
///   mutation violations, mirroring the issue queue's v5→v6 shape.
///   The v8→v9 step is CONDITIONAL: a v7 store reaches the step
///   before `apply_schema` has created the review tables (the chain
///   runs first, `open()` calls `apply_schema` afterwards), so the
///   step creates the table in its v9 shape when absent and ALTERs
///   only when it exists without the columns. The JSON counterpart
///   needs no envelope bump: the fields are additive
///   `#[serde(default)]` on the v1-born `review_queue.json` entries.
///
/// ## v10
///
/// - `review_ci_rejections` table: durable set of
///   `(owner, repo, pull_request, head_sha)` triples skipped by the
///   auto-review CI gate after a red combined status / check-run
///   rollup. The v9→v10 migration step is structural only
///   (`m_v4_v5` precedent); the table is created by `apply_schema`
///   via `SCHEMA_SQL`. JSON counterpart is the new v1-born
///   `review_ci_rejections.json` sidecar.
///
/// ## v11
///
/// - `review_state` gains `last_published_verdict`: the verdict of
///   the last generation whose sticky was actually published,
///   set only at publish-terminal save (the hybrid
///   `update_notify_on_change` notify gate reads it; the
///   completion-step `last_verdict` write cannot serve, since it
///   already holds the current verdict at publish time). The
///   v10→v11 step is CONDITIONAL like v8→v9: a pre-v8 store
///   reaches the step before `apply_schema` has created
///   `review_state`, so the step ALTERs only when the table
///   exists without the column. JSON counterpart needs no
///   envelope bump: the field is additive `#[serde(default)]`
///   on the v1-born `review_state.json` entries.
///
/// ## v12
///
/// - `review_state` gains the nine PR-A1a check-lane columns
///   (`check_state` … `check_next_attempt_at`): the pure
///   check-lifecycle FSM state, additive `#[serde(default)]` +
///   skip-at-default on the JSON side (envelope stays 1, v9/v11
///   precedent). The v11→v12 step is CONDITIONAL like v10→v11:
///   a pre-v8 store reaches the step before `apply_schema` has
///   created `review_state`, so the step ALTERs per missing
///   column only when the table exists.
///
/// ## v13
///
/// - P6-3b (#958) drops the issue-queue tables `queue_entries`
///   and `claims`. `claims` carries the FK into `queue_entries`,
///   so it drops first. The v12→v13 step is unconditional:
///   every pre-v13 store carries both tables (created by
///   `apply_schema` at v1), and `DROP TABLE IF EXISTS` keeps it
///   idempotent. This is the Phase 6 point of no return: a
///   pre-P6-3b binary refuses a v13 store with
///   `StoreVersionUnsupported` (higher-version rejection), so
///   rollback across the bump is closed.
pub const SCHEMA_VERSION: i64 = 13;

/// The last schema version that is deliberately rejected instead of
/// migrated. Keeping this explicit prevents a future schema bump from
/// accidentally turning the breaking v6 boundary into a silent upgrade.
pub const STALE_SCHEMA_VERSION: i64 = 6;

/// Name of the SQLite database file inside the state directory.
pub const DB_FILENAME: &str = "state.db";

// Schema DDL (applied atomically at open time).

const SCHEMA_SQL: &str = "
CREATE TABLE IF NOT EXISTS schema_version (
    version    INTEGER NOT NULL,
    migrated_at TEXT    NOT NULL
);

CREATE TABLE IF NOT EXISTS state_meta (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS checkpoints (
    run_id          TEXT NOT NULL,
    stage           TEXT NOT NULL,
    checkpoint_data TEXT,
    created_at      TEXT NOT NULL,
    operation_id    TEXT,
    remote_marker   TEXT,
    PRIMARY KEY (run_id, stage)
);

CREATE TABLE IF NOT EXISTS circuit_state (
    scope TEXT NOT NULL,
    scope_id TEXT NOT NULL,
    state TEXT NOT NULL DEFAULT 'closed',
    consecutive_failures INTEGER NOT NULL DEFAULT 0,
    last_failure_at INTEGER,
    opened_at INTEGER,
    last_probe_at INTEGER,
    PRIMARY KEY (scope, scope_id)
);

CREATE TABLE IF NOT EXISTS leases (
  issue_key  TEXT PRIMARY KEY,
  owner_id  TEXT NOT NULL,
  fencing_token INTEGER NOT NULL,
  expires_at  INTEGER NOT NULL,
  state  TEXT NOT NULL CHECK(state IN ('held', 'released', 'expired'))
);

CREATE TABLE IF NOT EXISTS oci_runs (
  run_id  TEXT PRIMARY KEY,
  container_id  TEXT,
  state  TEXT NOT NULL,
  engine  TEXT NOT NULL,
  created_at  TEXT NOT NULL,
  updated_at  TEXT NOT NULL,
  daemon_id TEXT NOT NULL,
  issue_id  TEXT NOT NULL,
  worker_command_sha256 TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_oci_runs_container_id ON oci_runs(container_id);
CREATE INDEX IF NOT EXISTS idx_oci_runs_daemon_id ON oci_runs(daemon_id);
CREATE INDEX IF NOT EXISTS idx_oci_runs_state ON oci_runs(state);

CREATE TABLE IF NOT EXISTS review_queue_entries (
    review_key   TEXT PRIMARY KEY,
    owner        TEXT NOT NULL,
    repo         TEXT NOT NULL,
    pull_request INTEGER NOT NULL,
    head_sha     TEXT NOT NULL,
    base_sha     TEXT NOT NULL,
    base_ref     TEXT NOT NULL,
    merge_base   TEXT NOT NULL,
    phase        TEXT NOT NULL,
    attempts     INTEGER NOT NULL DEFAULT 0,
    last_error   TEXT,
    last_run_id  TEXT,
    next_attempt_at TEXT,
    queued_at    TEXT NOT NULL,
    updated_at   TEXT NOT NULL,
    review_generation INTEGER NOT NULL DEFAULT 1,
    blocked_source TEXT,
    blocked_recovery_hint TEXT
);
CREATE INDEX IF NOT EXISTS idx_review_queue_repo ON review_queue_entries(owner, repo, pull_request);
CREATE INDEX IF NOT EXISTS idx_review_queue_phase ON review_queue_entries(phase);

CREATE TABLE IF NOT EXISTS review_state (
    owner        TEXT NOT NULL,
    repo         TEXT NOT NULL,
    pull_request INTEGER NOT NULL,
    last_reviewed_head_sha TEXT,
    last_verdict TEXT,
    last_published_verdict TEXT,
    last_reviewed_at TEXT,
    sticky_comment_id INTEGER,
    last_run_id  TEXT,
    review_generation INTEGER NOT NULL DEFAULT 1,
    publication_state TEXT NOT NULL DEFAULT 'pending',
    publication_attempt_count INTEGER NOT NULL DEFAULT 0,
    next_publish_at TEXT,
    last_publish_error TEXT,
    check_state TEXT NOT NULL DEFAULT 'never_started',
    check_head_sha TEXT,
    check_run_id INTEGER,
    check_review_generation INTEGER,
    check_conclusion TEXT,
    check_last_error TEXT,
    check_last_error_class TEXT,
    check_attempt_count INTEGER NOT NULL DEFAULT 0,
    check_next_attempt_at TEXT,
    PRIMARY KEY (owner, repo, pull_request)
);

CREATE TABLE IF NOT EXISTS review_history (
    review_run_id TEXT PRIMARY KEY,
    owner        TEXT NOT NULL,
    repo         TEXT NOT NULL,
    pull_request INTEGER NOT NULL,
    head_sha     TEXT NOT NULL,
    review_generation INTEGER NOT NULL,
    completed_at TEXT NOT NULL,
    result_json  TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_review_history_repo ON review_history(owner, repo, pull_request);
CREATE INDEX IF NOT EXISTS idx_review_history_pr ON review_history(pull_request);
CREATE INDEX IF NOT EXISTS idx_review_history_head_sha ON review_history(owner, repo, pull_request, head_sha);
CREATE INDEX IF NOT EXISTS idx_review_history_completed_at ON review_history(completed_at);

CREATE TABLE IF NOT EXISTS review_ci_rejections (
    owner        TEXT NOT NULL,
    repo         TEXT NOT NULL,
    pull_request INTEGER NOT NULL,
    head_sha     TEXT NOT NULL,
    PRIMARY KEY (owner, repo, pull_request, head_sha)
);
CREATE INDEX IF NOT EXISTS idx_review_ci_rejections_pr
    ON review_ci_rejections(owner, repo, pull_request);
";

// Open / initialise.

/// Open or create a versioned SQLite database at `path`. If the
/// database is new it is initialised with the current schema. If
/// it already exists the schema version is checked:
///
/// - Equal to [`SCHEMA_VERSION`] → open, apply any missing tables.
/// - Higher than [`SCHEMA_VERSION`] → reject with
///   [`CaduceusError::StoreVersionUnsupported`] (future schema, must
///   upgrade or reinitialise).
/// - Equal to [`STALE_SCHEMA_VERSION`] → reject with
///   [`CaduceusError::StateCorrupt`] (stale v6, must reinitialise).
/// - Lower → run the migration chain ([`SQLITE_MIGRATIONS`]).
///
/// The connection uses WAL mode for concurrent reads and is created
/// with `PRAGMA journal_mode=WAL`.
pub fn open(path: &Path) -> CaduceusResult<Connection> {
    let db_path = path.to_path_buf();
    let conn = Connection::open(path).map_err(|e| CaduceusError::StateCorrupt {
        path: db_path.clone(),
        message: format!("cannot open SQLite store at {}: {e}", path.display()),
    })?;

    // Enable WAL mode for read concurrency. The busy timeout
    // (5 s) keeps daemon/CLI writer contention on the single
    // WAL write slot from surfacing as an instant SQLITE_BUSY;
    // the default timeout is 0.
    conn.execute_batch(
        "PRAGMA journal_mode=WAL; PRAGMA foreign_keys=ON; PRAGMA busy_timeout=5000;",
    )
    .map_err(|e| CaduceusError::StateCorrupt {
        path: db_path.clone(),
        message: format!("cannot set pragmas: {e}"),
    })?;

    // Check / initialise schema version.
    let table_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='schema_version'",
            [],
            |row| row.get(0),
        )
        .map_err(|e| CaduceusError::StateCorrupt {
            path: db_path.clone(),
            message: format!("cannot probe schema_version table: {e}"),
        })?;

    if table_count == 0 {
        // Fresh database — initialise schema.
        init_schema(&conn, &db_path)?;
    } else {
        // Existing database — check version.
        let existing_version: i64 = conn
            .query_row("SELECT MAX(version) FROM schema_version", [], |row| {
                row.get(0)
            })
            .map_err(|e| CaduceusError::StateCorrupt {
                path: db_path.clone(),
                message: format!("cannot read schema_version: {e}"),
            })?;

        if existing_version > SCHEMA_VERSION {
            return Err(CaduceusError::StoreVersionUnsupported {
                backend: "sqlite",
                path: db_path,
                found: existing_version,
                supported: SCHEMA_VERSION,
                guidance: store_version_guidance(true),
            });
        }

        if existing_version == STALE_SCHEMA_VERSION {
            return Err(CaduceusError::StateCorrupt {
                path: db_path,
                message: format!(
                    "SQLite store has stale schema v6; v6 state is not migrated and must be reinitialized with fresh state. {}",
                    store_version_guidance(false)
                ),
            });
        }

        if existing_version < SCHEMA_VERSION {
            // Run the migration chain from existing_version toward
            // SCHEMA_VERSION. A step fires iff the store's current
            // version equals the step's `from`; one transaction + one
            // schema_version row write per step keeps the chain
            // idempotent and crash-resumable (D2).
            let mut current = existing_version;
            for step in SQLITE_MIGRATIONS {
                if current == STALE_SCHEMA_VERSION && step.from == STALE_SCHEMA_VERSION + 1 {
                    // Sanctioned era break: the chain is contiguous
                    // except across the v6 boundary (see
                    // `assert_registry_wellformed`). A store that
                    // entered below v7 and walked up to v6 mid-chain
                    // resumes at v7 so every later step — including
                    // the conditional ones and the v13 issue-table
                    // drop — actually fires, instead of stalling
                    // into the gap fallback below. (A real v6 store
                    // never reaches here: it is rejected above.)
                    current = step.from;
                }
                if current == step.from {
                    run_migration_step(&conn, &db_path, step)?;
                    current = step.to;
                }
            }
            if current < SCHEMA_VERSION {
                tracing::warn!(
                    from = current,
                    to = SCHEMA_VERSION,
                    "migration registry gap: chain reaches v{current}, below SCHEMA_VERSION v{SCHEMA_VERSION}; applying schema and recording the current version"
                );
                apply_schema(&conn, &db_path)?;
                record_version(&conn, &db_path)?;
            }
        }

        // Ensure missing tables are created (idempotent).
        apply_schema(&conn, &db_path)?;
    }

    Ok(conn)
}

fn init_schema(conn: &Connection, db_path: &Path) -> CaduceusResult<()> {
    let tx = conn
        .unchecked_transaction()
        .map_err(|e| CaduceusError::StateCorrupt {
            path: db_path.to_path_buf(),
            message: format!("cannot start init transaction: {e}"),
        })?;

    apply_schema_in_tx(&tx, db_path)?;
    record_version_in_tx(&tx, db_path)?;

    tx.commit().map_err(|e| CaduceusError::StateCorrupt {
        path: db_path.to_path_buf(),
        message: format!("cannot commit init transaction: {e}"),
    })?;

    Ok(())
}

fn apply_schema(conn: &Connection, db_path: &Path) -> CaduceusResult<()> {
    conn.execute_batch(SCHEMA_SQL)
        .map_err(|e| CaduceusError::StateCorrupt {
            path: db_path.to_path_buf(),
            message: format!("cannot apply schema: {e}"),
        })
}

fn apply_schema_in_tx(tx: &Transaction, db_path: &Path) -> CaduceusResult<()> {
    tx.execute_batch(SCHEMA_SQL)
        .map_err(|e| CaduceusError::StateCorrupt {
            path: db_path.to_path_buf(),
            message: format!("cannot apply schema in tx: {e}"),
        })
}

fn record_version(conn: &Connection, db_path: &Path) -> CaduceusResult<()> {
    let now = chrono::Utc::now().to_rfc3339();
    conn.execute(
        "INSERT INTO schema_version (version, migrated_at) VALUES (?1, ?2)",
        params![SCHEMA_VERSION, now],
    )
    .map_err(|e| CaduceusError::StateCorrupt {
        path: db_path.to_path_buf(),
        message: format!("cannot record schema version: {e}"),
    })?;
    Ok(())
}

fn record_version_in_tx(tx: &Transaction, db_path: &Path) -> CaduceusResult<()> {
    let now = chrono::Utc::now().to_rfc3339();
    tx.execute(
        "INSERT INTO schema_version (version, migrated_at) VALUES (?1, ?2)",
        params![SCHEMA_VERSION, now],
    )
    .map_err(|e| CaduceusError::StateCorrupt {
        path: db_path.to_path_buf(),
        message: format!("cannot record schema version in tx: {e}"),
    })?;
    Ok(())
}

/// One structural migration step in the SQLite chain.
///
/// The chain is declarative data: a step fires iff the store's current
/// `schema_version` equals `from`, runs inside ONE transaction, and
/// writes `to` to the `schema_version` row in that same transaction.
/// Structural-only — a step whose behaviour depends on which binary
/// opens the store is a version-semantics violation.
pub(crate) struct Migration {
    /// Version this step takes the store FROM (must equal the current
    /// `schema_version` row when it fires).
    pub from: i64,
    /// Version this step takes the store TO (written to the
    /// `schema_version` row in the same transaction as the DDL).
    pub to: i64,
    /// Human label used in logs and the test harness.
    pub label: &'static str,
    /// Structural DDL / data transform, executed inside one transaction.
    pub apply: fn(&Transaction) -> CaduceusResult<()>,
}

/// The declarative migration chain (D1/D4).
///
/// The chain ends at the current [`SCHEMA_VERSION`]: v6 is the
/// stale-reinitialise boundary ([`STALE_SCHEMA_VERSION`]) and the
/// v7→v8 review-era step is structural only — the three
/// review tables are created by `apply_schema` via `SCHEMA_SQL`.
const SQLITE_MIGRATIONS: &[Migration] = &[
    Migration {
        from: 1,
        to: 2,
        label: "checkpoints operation columns",
        apply: m_v1_v2,
    },
    Migration {
        from: 2,
        to: 3,
        label: "leases table (apply_schema)",
        apply: m_v2_v3,
    },
    Migration {
        from: 3,
        to: 4,
        label: "circuit_state replaces circuit_breakers",
        apply: m_v3_v4,
    },
    Migration {
        from: 4,
        to: 5,
        label: "oci_runs table (apply_schema)",
        apply: m_v4_v5,
    },
    Migration {
        from: 5,
        to: 6,
        label: "queue_entries blocked columns",
        apply: m_v5_v6,
    },
    Migration {
        from: 7,
        to: 8,
        label: "review-era structures",
        apply: m_v7_v8,
    },
    Migration {
        from: 8,
        to: 9,
        label: "review_queue_entries blocked columns",
        apply: m_v8_v9,
    },
    Migration {
        from: 9,
        to: 10,
        label: "review_ci_rejections table (apply_schema)",
        apply: m_v9_v10,
    },
    Migration {
        from: 10,
        to: 11,
        label: "review_state last_published_verdict column",
        apply: m_v10_v11,
    },
    Migration {
        from: 11,
        to: 12,
        label: "review_state check-lane columns",
        apply: m_v11_v12,
    },
    Migration {
        from: 12,
        to: 13,
        label: "drop issue queue tables (P6-3b)",
        apply: m_v12_v13,
    },
];

/// Validate the registry's chain invariants (D1/D4): steps are strictly
/// increasing, the chain starts at v1, no step migrates FROM the stale
/// boundary [`STALE_SCHEMA_VERSION`], and no step's `to` exceeds
/// [`SCHEMA_VERSION`]. Contiguity is required across consecutive steps
/// EXCEPT across the stale boundary: v6 is reinitialise-only by policy,
/// so a step starting at v7 (after the deliberate 6→7 era break, which
/// carries no registry entry) is a sanctioned discontinuity, not a gap.
pub fn assert_registry_wellformed() -> CaduceusResult<()> {
    let steps = SQLITE_MIGRATIONS;
    if steps.is_empty() {
        return Err(CaduceusError::Other(
            "migration registry must not be empty".to_string(),
        ));
    }
    if steps[0].from != 1 {
        return Err(CaduceusError::Other(format!(
            "migration registry must start at v1, found v{}",
            steps[0].from
        )));
    }
    for (i, step) in steps.iter().enumerate() {
        if step.from >= step.to {
            return Err(CaduceusError::Other(format!(
                "migration registry step {i} ({}) is not upward: v{} → v{}",
                step.label, step.from, step.to
            )));
        }
        if step.from == STALE_SCHEMA_VERSION {
            return Err(CaduceusError::Other(format!(
                "migration registry step {i} ({}) would migrate the stale v{STALE_SCHEMA_VERSION} boundary, which is reinitialise-only by policy",
                step.label
            )));
        }
        if step.to > SCHEMA_VERSION {
            return Err(CaduceusError::Other(format!(
                "migration registry step {i} ({}) targets v{} above SCHEMA_VERSION v{SCHEMA_VERSION}; bump SCHEMA_VERSION in the same change",
                step.label, step.to
            )));
        }
        if i > 0 && step.from != steps[i - 1].to {
            // The v6 boundary is the sanctioned discontinuity: v6 is
            // reinitialise-only and v7 arrived as a policy era change
            // with no registry entry, so a step starting at v7 after a
            // chain that ended at v6 is well-formed.
            let across_stale_boundary =
                steps[i - 1].to == STALE_SCHEMA_VERSION && step.from == STALE_SCHEMA_VERSION + 1;
            if !across_stale_boundary {
                return Err(CaduceusError::Other(format!(
                    "migration registry gap at step {i} ({}): starts at v{} but previous step ends at v{}",
                    step.label,
                    step.from,
                    steps[i - 1].to
                )));
            }
        }
    }
    Ok(())
}

/// Expose the migration registry as `(from, to, label)` triples so
/// tests (and) can assert chain invariants and iterate the
/// chain without reaching into the registry internals.
pub fn sqlite_migration_chain() -> Vec<(i64, i64, &'static str)> {
    SQLITE_MIGRATIONS
        .iter()
        .map(|migration| (migration.from, migration.to, migration.label))
        .collect()
}

/// Execute one registry step inside its own transaction, then write the
/// step's target version into `schema_version` in the same transaction
/// (D2: one step = one transaction = one visible version bump). A crash
/// between steps leaves the store at the last committed version; the
/// next open re-enters the chain from there.
fn run_migration_step(conn: &Connection, db_path: &Path, step: &Migration) -> CaduceusResult<()> {
    let tx = conn
        .unchecked_transaction()
        .map_err(|e| CaduceusError::StateCorrupt {
            path: db_path.to_path_buf(),
            message: format!("cannot start migration transaction ({}): {e}", step.label),
        })?;
    (step.apply)(&tx).map_err(|e| CaduceusError::StateCorrupt {
        path: db_path.to_path_buf(),
        message: format!("{} migration failed: {e}", step.label),
    })?;
    let now = chrono::Utc::now().to_rfc3339();
    tx.execute(
        "INSERT INTO schema_version (version, migrated_at) VALUES (?1, ?2)",
        params![step.to, now],
    )
    .map_err(|e| CaduceusError::StateCorrupt {
        path: db_path.to_path_buf(),
        message: format!("cannot record schema version {}: {e}", step.to),
    })?;
    tx.commit().map_err(|e| CaduceusError::StateCorrupt {
        path: db_path.to_path_buf(),
        message: format!("cannot commit migration transaction ({}): {e}", step.label),
    })?;
    Ok(())
}

/// Migrate from schema v1 to v2 by adding the `operation_id` and
/// `remote_marker` columns to the `checkpoints` table. Both columns
/// are nullable so existing rows get NULL defaults.
fn m_v1_v2(tx: &Transaction) -> CaduceusResult<()> {
    tx.execute_batch(
        "ALTER TABLE checkpoints ADD COLUMN operation_id TEXT;
         ALTER TABLE checkpoints ADD COLUMN remote_marker TEXT;",
    )
    .map_err(|e| CaduceusError::Other(format!("v1→v2 ALTER checkpoints: {e}")))?;
    Ok(())
}

/// Migrate from schema v2 to v3. The `leases` table is created by
/// `apply_schema`, so this is a no-op migration that exists for
/// the migration wiring convention.
fn m_v2_v3(tx: &Transaction) -> CaduceusResult<()> {
    // The `leases` table is created by `apply_schema` via `SCHEMA_SQL`.
    // No ALTER TABLE statements are needed for v2→v3.
    let _ = tx;
    Ok(())
}

/// Migrate from schema v3 to v4. Drops the dead `circuit_breakers`
/// table and creates the new `circuit_state` table via `apply_schema`.
fn m_v3_v4(tx: &Transaction) -> CaduceusResult<()> {
    tx.execute_batch("DROP TABLE IF EXISTS circuit_breakers;")
        .map_err(|e| CaduceusError::Other(format!("v3→v4 DROP circuit_breakers: {e}")))?;
    Ok(())
}

/// Migrate from schema v4 to v5. The `oci_runs` table is created by
/// `apply_schema`, so this is a no-op migration that exists for the
/// migration wiring convention.
fn m_v4_v5(tx: &Transaction) -> CaduceusResult<()> {
    // The `oci_runs` table is created by `apply_schema` via `SCHEMA_SQL`.
    // No ALTER TABLE statements are needed for v4→v5.
    let _ = tx;
    Ok(())
}

/// Migrate from schema v5 to v6 by adding `blocked_source` and
/// `blocked_recovery_hint` columns to `queue_entries`. Both columns
/// are nullable so existing rows get NULL defaults.
fn m_v5_v6(tx: &Transaction) -> CaduceusResult<()> {
    tx.execute_batch(
        "ALTER TABLE queue_entries ADD COLUMN blocked_source TEXT;
         ALTER TABLE queue_entries ADD COLUMN blocked_recovery_hint TEXT;",
    )
    .map_err(|e| CaduceusError::Other(format!("v5→v6 ALTER queue_entries: {e}")))?;
    Ok(())
}

/// Migrate from schema v7 to v8. The three review-era tables
/// (`review_queue_entries`, `review_state`, `review_history`) and
/// their indexes are created by `apply_schema` via `SCHEMA_SQL`, so
/// this is a structural no-op that exists for the migration wiring
/// convention (`m_v2_v3` precedent). No data transform: there is no
/// pre-v8 review data by construction.
fn m_v7_v8(tx: &Transaction) -> CaduceusResult<()> {
    // The review tables are created by `apply_schema` via
    // `SCHEMA_SQL`. No ALTER TABLE / data statements are needed for
    // v7→v8.
    let _ = tx;
    Ok(())
}

/// Migrate from schema v8 to v9 by adding `blocked_source` and
/// `blocked_recovery_hint` to `review_queue_entries` (the
/// `m_v5_v6` precedent). CONDITIONAL: a v7 store reaches this step
/// BEFORE `apply_schema` has created the review tables (`open()` runs
/// the chain first and calls `apply_schema` afterwards), so the table
/// may not exist yet — in that case create it in its v9 shape here
/// (idempotent `IF NOT EXISTS`); `apply_schema` no-ops on it.
fn m_v8_v9(tx: &Transaction) -> CaduceusResult<()> {
    let table_exists: bool = tx
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='table'
             AND name='review_queue_entries'",
            [],
            |r| r.get::<_, i64>(0),
        )
        .map(|n| n > 0)
        .map_err(|e| CaduceusError::Other(format!("v8→v9 probe: {e}")))?;
    if !table_exists {
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS review_queue_entries (
                review_key   TEXT PRIMARY KEY,
                owner        TEXT NOT NULL,
                repo         TEXT NOT NULL,
                pull_request INTEGER NOT NULL,
                head_sha     TEXT NOT NULL,
                base_sha     TEXT NOT NULL,
                base_ref     TEXT NOT NULL,
                merge_base   TEXT NOT NULL,
                phase        TEXT NOT NULL,
                attempts     INTEGER NOT NULL DEFAULT 0,
                last_error   TEXT,
                last_run_id  TEXT,
                next_attempt_at TEXT,
                queued_at    TEXT NOT NULL,
                updated_at   TEXT NOT NULL,
                review_generation INTEGER NOT NULL DEFAULT 1,
                blocked_source TEXT,
                blocked_recovery_hint TEXT
            );",
        )
        .map_err(|e| CaduceusError::Other(format!("v8→v9 create review_queue_entries: {e}")))?;
        return Ok(());
    }
    let has_blocked: bool = tx
        .prepare("PRAGMA table_info(review_queue_entries)")
        .map_err(|e| CaduceusError::Other(format!("v8→v9 pragma: {e}")))?
        .query_map([], |r| r.get::<_, String>(1))
        .map_err(|e| CaduceusError::Other(format!("v8→v9 pragma query: {e}")))?
        .filter_map(|c| c.ok())
        .any(|col| col == "blocked_recovery_hint");
    if !has_blocked {
        tx.execute_batch(
            "ALTER TABLE review_queue_entries ADD COLUMN blocked_source TEXT;
             ALTER TABLE review_queue_entries ADD COLUMN blocked_recovery_hint TEXT;",
        )
        .map_err(|e| CaduceusError::Other(format!("v8→v9 ALTER review_queue_entries: {e}")))?;
    }
    Ok(())
}

/// Migrate from schema v9 to v10. The `review_ci_rejections` table is
/// created by `apply_schema` via `SCHEMA_SQL`, so this is a structural
/// no-op (`m_v4_v5` / `m_v7_v8` precedent).
fn m_v9_v10(tx: &Transaction) -> CaduceusResult<()> {
    let _ = tx;
    Ok(())
}

/// Migrate from schema v10 to v11: add `review_state.
/// last_published_verdict`. CONDITIONAL like `m_v8_v9`: a pre-v8
/// store reaches this step before `apply_schema` has created
/// `review_state`, so the step is a no-op when the table is
/// absent (the v11 `SCHEMA_SQL` shape creates it afterwards) and
/// ALTERs only when the table exists without the column.
fn m_v10_v11(tx: &Transaction) -> CaduceusResult<()> {
    let table_exists: bool = tx
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='table'
             AND name='review_state'",
            [],
            |r| r.get::<_, i64>(0),
        )
        .map(|n| n > 0)
        .map_err(|e| CaduceusError::Other(format!("v10→v11 probe: {e}")))?;
    if !table_exists {
        return Ok(());
    }
    let has_column: bool = tx
        .prepare("PRAGMA table_info(review_state)")
        .map_err(|e| CaduceusError::Other(format!("v10→v11 pragma: {e}")))?
        .query_map([], |r| r.get::<_, String>(1))
        .map_err(|e| CaduceusError::Other(format!("v10→v11 pragma query: {e}")))?
        .filter_map(|c| c.ok())
        .any(|col| col == "last_published_verdict");
    if !has_column {
        tx.execute_batch("ALTER TABLE review_state ADD COLUMN last_published_verdict TEXT;")
            .map_err(|e| CaduceusError::Other(format!("v10→v11 ALTER review_state: {e}")))?;
    }
    Ok(())
}

/// Migrate from schema v11 to v12: add the nine PR-A1a check-lane
/// columns to `review_state`. CONDITIONAL like `m_v10_v11`: a
/// pre-v8 store reaches this step before `apply_schema` has
/// created `review_state`, so the step is a no-op when the table
/// is absent (the v12 `SCHEMA_SQL` shape creates it afterwards).
/// Per-column probing makes a partially pre-seeded shape
/// idempotent.
fn m_v11_v12(tx: &Transaction) -> CaduceusResult<()> {
    let table_exists: bool = tx
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='table'
             AND name='review_state'",
            [],
            |r| r.get::<_, i64>(0),
        )
        .map(|n| n > 0)
        .map_err(|e| CaduceusError::Other(format!("v11→v12 probe: {e}")))?;
    if !table_exists {
        return Ok(());
    }
    let existing: Vec<String> = tx
        .prepare("PRAGMA table_info(review_state)")
        .map_err(|e| CaduceusError::Other(format!("v11→v12 pragma: {e}")))?
        .query_map([], |r| r.get::<_, String>(1))
        .map_err(|e| CaduceusError::Other(format!("v11→v12 pragma query: {e}")))?
        .filter_map(|c| c.ok())
        .collect();
    let missing: &[(&str, &str)] = &[
        ("check_state", "TEXT NOT NULL DEFAULT 'never_started'"),
        ("check_head_sha", "TEXT"),
        ("check_run_id", "INTEGER"),
        ("check_review_generation", "INTEGER"),
        ("check_conclusion", "TEXT"),
        ("check_last_error", "TEXT"),
        ("check_last_error_class", "TEXT"),
        ("check_attempt_count", "INTEGER NOT NULL DEFAULT 0"),
        ("check_next_attempt_at", "TEXT"),
    ];
    let mut batch = String::new();
    for (column, ddl) in missing {
        if !existing.iter().any(|c| c.as_str() == *column) {
            batch.push_str(&format!(
                "ALTER TABLE review_state ADD COLUMN {column} {ddl};"
            ));
        }
    }
    if !batch.is_empty() {
        tx.execute_batch(&batch)
            .map_err(|e| CaduceusError::Other(format!("v11→v12 ALTER review_state: {e}")))?;
    }
    Ok(())
}

/// Migrate from schema v12 to v13: drop the issue-queue tables
/// `claims` and `queue_entries` (P6-3b, #958). `claims` carries
/// the FK into `queue_entries`, so it drops first. Unconditional
/// and idempotent (`IF EXISTS`): every pre-v13 store has both
/// tables from `apply_schema` at v1.
fn m_v12_v13(tx: &Transaction) -> CaduceusResult<()> {
    tx.execute_batch(
        "DROP TABLE IF EXISTS claims;
         DROP TABLE IF EXISTS queue_entries;",
    )
    .map_err(|e| CaduceusError::Other(format!("v12→v13 DROP issue queue tables: {e}")))?;
    Ok(())
}

/// Open or create the database under `state_dir`.
pub fn open_in(state_dir: &Path) -> CaduceusResult<Connection> {
    let path = state_dir.join(DB_FILENAME);
    open(&path)
}

/// Checkpoint the WAL for the store in `state_dir` with
/// TRUNCATE semantics: fold frames back into the main database
/// file and reset the `-wal` file to zero length so it cannot
/// grow without bound between process starts. When readers hold
/// the WAL the checkpoint reports busy and folds nothing — that
/// is not an error (the next checkpoint retries, and un-checkpointed
/// frames remain recoverable on next open). A missing database
/// is a no-op rather than creating an empty store just to
/// checkpoint it.
pub fn checkpoint_wal(state_dir: &Path) -> CaduceusResult<()> {
    let db_path = state_dir.join(DB_FILENAME);
    if !db_path.exists() {
        return Ok(());
    }
    let conn = open_in(state_dir)?;
    let (busy, _log_frames, _checkpointed_frames): (i64, i64, i64) = conn
        .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })
        .map_err(|e| CaduceusError::StateCorrupt {
            path: db_path.clone(),
            message: format!("wal_checkpoint failed: {e}"),
        })?;
    let _ = busy;
    Ok(())
}

/// Operator-facing name for a `PRAGMA auto_vacuum` value.
pub fn auto_vacuum_mode_name(mode: i64) -> &'static str {
    match mode {
        1 => "full",
        2 => "incremental",
        _ => "none",
    }
}

/// Size and integrity snapshot of the SQLite store in a state
/// directory, as reported by `caduceus doctor` and consumed by
/// the vacuum paths to prove their effect. A missing database
/// reports `present: false` with zeroed sizes rather than
/// creating an empty store as a side effect.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct SqliteStoreReport {
    /// Whether `state.db` exists at all.
    pub present: bool,
    /// Main database file size in bytes.
    pub db_bytes: u64,
    /// WAL sidecar size in bytes (0 when absent).
    pub wal_bytes: u64,
    /// Pages on the freelist: freed by deletes but not yet
    /// returned to the operating system.
    pub freelist_pages: u64,
    /// Total pages in the database file.
    pub page_count: u64,
    /// `auto_vacuum` mode name: `none`, `full`, or `incremental`.
    pub auto_vacuum_mode: String,
    /// Whether `PRAGMA quick_check` returned exactly `ok`.
    pub quick_check_ok: bool,
}

/// Snapshot the store in `state_dir` without mutating rows. The
/// database is opened through the normal path, which validates
/// the schema version and applies idempotent schema additions.
pub fn store_report(state_dir: &Path) -> CaduceusResult<SqliteStoreReport> {
    let db_path = state_dir.join(DB_FILENAME);
    if !db_path.exists() {
        return Ok(SqliteStoreReport {
            auto_vacuum_mode: auto_vacuum_mode_name(0).to_string(),
            quick_check_ok: true,
            ..Default::default()
        });
    }
    let conn = open_in(state_dir)?;
    let pragma_i64 = |sql: &str| -> CaduceusResult<i64> {
        conn.query_row(sql, [], |row| row.get(0))
            .map_err(|e| CaduceusError::StateCorrupt {
                path: db_path.clone(),
                message: format!("cannot read {sql}: {e}"),
            })
    };
    let freelist_pages = pragma_i64("PRAGMA freelist_count")?;
    let page_count = pragma_i64("PRAGMA page_count")?;
    let auto_vacuum = pragma_i64("PRAGMA auto_vacuum")?;

    let quick_check_rows: Vec<String> = {
        let mut stmt =
            conn.prepare("PRAGMA quick_check")
                .map_err(|e| CaduceusError::StateCorrupt {
                    path: db_path.clone(),
                    message: format!("cannot prepare quick_check: {e}"),
                })?;
        let rows = stmt
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(|e| CaduceusError::StateCorrupt {
                path: db_path.clone(),
                message: format!("quick_check failed: {e}"),
            })?;
        let mut collected = Vec::new();
        for row in rows {
            collected.push(row.map_err(|e| CaduceusError::StateCorrupt {
                path: db_path.clone(),
                message: format!("quick_check failed: {e}"),
            })?);
        }
        collected
    };

    let db_bytes = std::fs::metadata(&db_path).map_or(0, |m| m.len());
    let wal_bytes =
        std::fs::metadata(state_dir.join(format!("{DB_FILENAME}-wal"))).map_or(0, |m| m.len());

    Ok(SqliteStoreReport {
        present: true,
        db_bytes,
        wal_bytes,
        freelist_pages: u64::try_from(freelist_pages).unwrap_or(0),
        page_count: u64::try_from(page_count).unwrap_or(0),
        auto_vacuum_mode: auto_vacuum_mode_name(auto_vacuum).to_string(),
        quick_check_ok: quick_check_rows.len() == 1 && quick_check_rows[0] == "ok",
    })
}

/// Return up to 1024 freed pages to the operating system and
/// refresh planner statistics (`PRAGMA optimize`). Returns the
/// number of freelist pages released. On stores whose
/// `auto_vacuum` mode is not `INCREMENTAL` the vacuum pragma is
/// a silent no-op and this returns 0; retrofitting a store is
/// an operator action (`migrate-state
/// --rebuild-incremental-vacuum`).
pub fn incremental_vacuum(state_dir: &Path) -> CaduceusResult<u64> {
    let db_path = state_dir.join(DB_FILENAME);
    if !db_path.exists() {
        return Ok(0);
    }
    let conn = open_in(state_dir)?;
    let before: i64 = conn
        .query_row("PRAGMA freelist_count", [], |row| row.get(0))
        .map_err(|e| CaduceusError::StateCorrupt {
            path: db_path.clone(),
            message: format!("cannot read freelist_count: {e}"),
        })?;
    conn.execute_batch("PRAGMA incremental_vacuum(1024); PRAGMA optimize;")
        .map_err(|e| CaduceusError::StateCorrupt {
            path: db_path.clone(),
            message: format!("incremental_vacuum failed: {e}"),
        })?;
    let after: i64 = conn
        .query_row("PRAGMA freelist_count", [], |row| row.get(0))
        .map_err(|e| CaduceusError::StateCorrupt {
            path: db_path.clone(),
            message: format!("cannot read freelist_count: {e}"),
        })?;
    Ok(u64::try_from(before.saturating_sub(after)).unwrap_or(0))
}
