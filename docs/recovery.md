# Recovery

Never hand-edit daemon state, review claims, or run artifacts directly; use
the CLI commands below so locks and atomic writes hold. That includes:

- SQLite store: `state.db` (plus `state.db-wal` and `state.db-shm`)
- Review store: `review_queue.json`, `review_state.json`,
  `review_history.json`, `review_ci_rejections.json`, and `review-claims/`
- Metadata: `state_meta.json`
- Run artifacts: `runs/`, `capture/`, `oci-runs/`, and the lock files
  `scheduler.lock`, `daemon.lock`, `review.lock`, and `loop.lock`

`state.json` and `claims/` are inert 2.x fossils — no code reads them; see
[migration.md](migration.md). `state_backend` selects where state lives:
`json` (the default) or `sqlite`. Flag, exit-code, and JSON-envelope
details for every command live in the [CLI reference](cli.md); this page
covers choosing and sequencing them.

## Detect corruption

- `caduceus status` exits `1` on corrupt state, `2` when no state exists
  yet, and `0` otherwise.
- `caduceus status --json` separates the two metadata signals: an
  unparseable `state_meta.json` reports `diagnostic: "corrupt_state"`
  with `state_corrupt: false` (exit `1`); a leftover `state_meta.corrupt`
  marker reports `state_corrupt: true` with a `null` diagnostic (exit `0`).
- A corrupt review store surfaces `diagnostic: "corrupt_review_state"` on
  `caduceus review list --json` and exits non-zero after printing the
  envelope; `caduceus status` instead appends a note to `report.diagnostics`
  and still exits `0`. The SQLite backend has no marker file —
  `state_corrupt` is always `false` there — so its review-store
  corruption surfaces only through those two signals.
- A daemon tick that hits corruption fails with a `StateCorrupt` error and
  a non-zero exit.

Corrupt originals are never silently truncated: reads fail loudly, and a
corrupt `state_meta.json` is quarantined as `state_meta.json.corrupt-<ts>`
before anything replaces it. Do not delete `state.db-wal` or `state.db-shm`
by hand.

## Recover a stuck review

Always run a mutating command with `--dry-run` first. Guard rules (phase
refusals, live-claim refusals, lock behaviour) are defined per command in
the [CLI reference](cli.md); the table below is only the choice between
them.

| Situation | Command |
|---|---|
| Inspect a stuck review | `caduceus review show owner/repo PR` |
| Retry a terminal review (same generation) | `caduceus review reset owner/repo PR` |
| Start a fresh review generation | `caduceus review reprocess owner/repo PR` |
| Drop a review (history retained) | `caduceus review remove owner/repo PR` |

Notes that decide real recoveries:

- `reset` returns a `Failed`, `Skipped`, or `NeedsAttention` review to
  `Queued` in the same generation and clears the retry counter;
  `reprocess` bumps the generation, re-arms publication, and clears
  backoff.
- `remove` drops the queue entry and the per-PR sidecar only. It never
  deletes the worktree, remote branch, or pull request, and the PR becomes
  eligible again on the next discovery pass.
- A mutation violation is terminal in `NeedsAttention`; retry cannot fix a
  contract violation. Inspect the preserved worktree through `review show`.
- A red-CI head under the default CI gate is recorded and skipped, but
  the rejection is re-checked after a failure backoff: once the same
  SHA's CI is no longer failing it is admitted automatically — a new
  head or `/caduceus review` comment is not needed.

## Migrate to SQLite and vacuum

- `migrate-state --to-sqlite` imports the review rows (queue, state,
  history, CI rejections) into `state.db` and flips `state_backend` to
  `sqlite` in the config. JSON files stay on disk; review tables that
  already hold rows are skipped.
- `migrate-state --rebuild-incremental-vacuum` retrofits
  `auto_vacuum=INCREMENTAL` onto an existing store; the prior database is
  preserved as `state.db.backup-<ts>.<pid>.pre-vacuum`.
- `migrate-state --full-vacuum` reclaims the SQLite freelist immediately.
- Every mode takes `--dry-run` and refuses while a tick holds the lock.

Rollback after `--to-sqlite` is config-side: set `state_backend` back to
`json`; the preserved JSON files are the pre-migration state. Verify with
`caduceus status --json` before restarting ticks.

## Corruption playbooks

Stop the daemon (no tick in flight) before either playbook.

### JSON backend

1. Copy the corrupt review-store files aside for evidence. Do not edit
   them in place.
2. Restore a known-good copy while the daemon is stopped, or — with no
   copy — move the corrupt file aside and let a fresh, empty store
   re-admit watched-repo PRs on the next discovery pass.
3. Verify `caduceus status --json` and `caduceus review list --json`
   report no corruption, then restart.

### SQLite backend

```bash
sqlite3 <state_dir>/state.db "PRAGMA integrity_check;"
sqlite3 <state_dir>/state.db ".backup <state_dir>/state.db.backup-<ts>"
```

1. Stop the daemon and run the integrity check above.
2. Back up before touching anything (the `.backup` line above).
3. Restore a known-good `state.db.backup-*` copy, or rebuild from a
   `.dump` you trust.
4. Verify `integrity_check` passes and `caduceus status --json` shows no
   corrupt diagnostic, then restart.

A store written by a newer caduceus — or a pre-3.0 store — is
refused at open with guidance naming this page: upgrade the daemon, or
move the state directory aside and reinitialise. A fresh store starts
empty; watched-repo PRs are re-admitted on the next discovery pass.

## Backups and retention

The daemon sweeps its own timestamped backups and corruption archives
(`state_meta.json.corrupt-*`, `state.db.corrupt-*`, and the 2.x-era
`state.json.bak-*` / `state.json.corrupt-*` fossils) and older run
artifacts once they pass `run_retention_days` (default 30 days).
Operator-made `state.db.backup-*` copies are never matched by that sweep.
Stale worktrees are reclaimed by `caduceus worktree-gc` and the tick's
automatic GC; see the [CLI reference](cli.md).

For a manual snapshot, copy sparingly: the snapshot copy set =
config + `state.db`(+WAL) only (`config.yaml`, `state.db`, and
`state.db-wal` when present). Everything else stays behind — the
exclude list incl. capabilities/env/capture artefacts covers the
regenerable `llm-capabilities.json` cache, daemon-private
`caduceus_env_*.env` files, `capture/`, and `oci-runs/`. Copy while
the daemon is stopped so `state.db` and its WAL are consistent.

## When to file a bug

File a bug for a false-positive corruption report, a refused valid
recovery, or misbehaviour after recovery. Attach `caduceus status --json`
output, the daemon log, and a copy of the corrupt archive.

Caution: these artifacts can contain secrets and tokens. Redact them
before attaching anything, and when the state itself is sensitive, prefer
a private reporting channel over a public bug tracker.
