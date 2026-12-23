# Migration Guide

Operator guide for the v2.0.0 Investigation removal (Auto Review and code
tickets only). Later 2.x releases do not repeat this migration. Soft-wrap
prose at ~80 characters.

## Label standardisation

| Label | Role today |
| --- | --- |
| `autofix` (or `ticket_label_code`) | Code / handoff tickets — still active |
| `autofix-investigate` | Removed with Investigation (v2.0.0) |
| `autoreview` | Reserved; **inert** — does not gate PR review |

Legacy emoji `🤖 auto-fix` still translates at config load to `autofix` with a
one-time warning. Re-label open issues to the canonical name; the daemon polls
only the canonical label.

## Upgrading from the 1.0.0 in-tree tree (Investigation deprecated era)

The 1.0.0 tree deprecated Investigation but kept it active: admissions
continued with deprecation warnings; in-flight work drained normally. Auto
Review was available and optional (`executor_mode: oci` + `sandbox:`
+ `auto_review.enabled: true`). Run `caduceus doctor` before enabling.

### Before you upgrade (pre-1.0.0 → 1.0.0-era)

1. Stop the daemon.
2. `caduceus queue show` — note investigation entries; they keep running under
   the 1.0.0-era binary.
3. Optional: configure OCI + `auto_review` to start reviewing PRs.

### What happens at first open (pre-1.0.0 → 1.0.0-era)

- Structural migration: SQLite v7 → v8, JSON envelope bump.
- Non-terminal Investigation rows are **not** terminated.
- Investigation admissions keep working with deprecation warnings.

## Direct upgrade pre-1.0.0 → 2.0.0 (skipping the 1.0.0-era binary)

Same as 2.0.0 below: startup reconcile terminates and archives non-terminal
investigation entries on first open. See
[docs/release-notes.md](release-notes.md).

## Upgrading to 2.0.0 (Investigation removed)

### Before you upgrade

1. **Stop the daemon.**
2. **Check for investigation work:**
   ```bash
   caduceus queue show
   ```
Note any entry whose ticket type is `investigation` — the upgrade
will terminate and archive those rows.
3. **Remove `ticket_label_investigation`** from config if present. That key now
   fails load (`unknown field`). Use `auto_review:` for PR review instead.

### What happens at first open

Startup reconcile runs on first store open (JSON and SQLite):

| Pre-upgrade phase (investigation rows) | Post-upgrade |
| -------------------------------------- | ------------ |
| `queued`                               | `skipped`    |
| `in_progress`                          | `skipped`    |
| `awaiting_review`                      | `skipped`    |
| `done` / `skipped` (already terminal)  | unchanged    |

Terminated rows are archived (`investigation_archived`,
`source=reconcile/startup`) and announced with a WARN-level
`review_migration_terminated_investigation` event. The pass is idempotent.

### Re-filing terminated work

Investigation is gone. For each archived investigation entry:

1. If the issue still needs automated code changes, label it `autofix` (or your
   `ticket_label_code`).
2. For PR review, enable Auto Review (OCI required) — see
   [docs/auto-review.md](auto-review.md) and `caduceus doctor`.
3. Findings from skipped investigation rows are not recovered; reopen or comment
   on the issue manually if needed.

### Rollback

2.0.0 stores remain loadable by a 1.0.0-era binary only if no reconcile
terminations have fired. After termination, those rows appear as `skipped`
under 1.0.0-era. To re-queue them, restore the pre-upgrade state backup before
restarting under the older binary. Schema-10 stores will not open on an older
binary at all.

### Compatibility surface

Parse-compat for old investigation rows lives in
`src/state/queue/legacy_investigation.rs`. Do not delete it while any supported
upgrade path from a pre-2.0.0 store remains.

## Switching the state backend to SQLite

Use this when the operator config still has `state_backend: json` (or the
default) and you want Caduceus to own queue, meta, and Auto Review state in
`state.db`.

1. **Stop the daemon.**
2. Optional: `caduceus queue show` and `caduceus review` so you know what
   will move.
3. Dry-run, then migrate:
   ```bash
   caduceus migrate-state --to-sqlite --dry-run
   caduceus migrate-state --to-sqlite
   ```
4. Confirm the CLI summary lists issue entries plus review row counts
   (queue / state / history / CI rejections). Non-empty review tables already
   present in SQLite are skipped and named in the summary.

What moves:

- `state.json` → `queue_entries`
- `state_meta.json` → `state_meta`
- `review_queue.json` → `review_queue_entries`
- `review_state.json` → `review_state` (preserves `last_reviewed_head_sha`)
- `review_history.json` → `review_history`
- `review_ci_rejections.json` → `review_ci_rejections`

JSON files remain on disk as backups. `review-claims/` is shared by both
backends and is not copied. When a config path resolves (`CADUCEUS_CONFIG` or
the standalone default path), the migrator writes `state_backend: sqlite`
atomically.

Rollback: set `state_backend: json` again and restart. Do not delete the JSON
sidecars if you may need them. Schema-10 SQLite stores will not open on older
binaries that predate the review tables.

## Hermes-root config no longer loaded

`$HERMES_HOME/config.yaml` is no longer a configuration source. Older
installs may keep their `caduceus:` section in that file; move or copy
the section to `~/.config/caduceus/config.yaml`, or point
`CADUCEUS_CONFIG` at the existing file. `caduceus setup` writes a fresh
standalone config and leaves the old file untouched.

## Issue-store stop-use and schema inventory (Phase 6, 3.0)

The issue queue store was removed in two releases. The first
(stop-use, P6-3a, #957) made the daemon ignore it: the tick no
longer opens the issue queue store, dispositions leftover issue
entries, reaps or quarantines `claims/` files, or consults
`claims/` files in worktree GC. The second (drop, P6-3b, #958)
deletes the store, its CLI surface, and its migrator arms, and
bumps the SQLite schema to v13, dropping the queue tables. That
bump is the Phase 6 point of no return: a pre-P6-3b binary
refuses a v13 store outright (see Rollback below).

### Live schema inventory

SQLite store (`state.db`, `schema_version` = 13; SCHEMA_VERSION
in `src/state/store.rs`):

| Table | P6-3a (stop-use) | P6-3b (drop) |
| --- | --- | --- |
| `schema_version` | unchanged (12) | bumped to 13 |
| `queue_entries` | ignored by the daemon tick | dropped |
| `claims` | ignored (created at open; the current binary never writes it) | dropped |
| `checkpoints` | keeper | keeper |
| `circuit_state` | keeper | keeper |
| `leases` | keeper | keeper |
| `state_meta` | keeper | keeper |
| `oci_runs` (+ indexes) | keeper | keeper |
| `review_queue_entries` | keeper | keeper |
| `review_state` | keeper | keeper |
| `review_history` | keeper | keeper |
| `review_ci_rejections` | keeper | keeper |

File side (JSON backend): `state.json` (queue envelope version
2) and the `claims/` claim files (version 1) are inert fossils:
no code reads or writes them, and operators may delete them.
`review-claims/` is keeper surface and unaffected.

Operator surfaces: the `caduceus queue` CLI surface is deleted
with the drop, as are the `migrate-state` queue arms (including
`--from` JSON import). `caduceus status` no longer reads the
queue tables (status schema 7.11.0).

### Rollback

Stop-use (v12) stores remained openable by the pre-stop-use
binary. The P6-3b bump to v13 closes rollback: a pre-P6-3b
binary refuses a v13 store with `StoreVersionUnsupported`
(higher schema version), and its `apply_schema` would in any
case recreate the dropped tables empty. Back up `state.db`
before upgrading past this release; do not downgrade the binary
against a v13 store.

### Fixture provenance

Compatibility fixtures live under `tests/fixtures/state/`
(`pre-n/`, `n-era/`, `n-era-investigation/`), each with an
`ORIGIN.md` recording how the artifacts were produced. The
P6-3b upgrade rehearsal (`tests/state/upgrade_rehearsal_test.rs`)
replays a hand-built v12 store with seeded keeper rows, a copied
n-era v12 database, and a JSON-only fossil directory; keeper
tables and rows survive, the issue tables drop, and fossils stay
byte-identical.
