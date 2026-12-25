# Recovery

Never hand-edit daemon state, claim files, or transcripts directly; use the
CLI commands below so locks and atomic writes hold. That includes:

- Issue queue: `state.json`, `state_meta.json`, `state.db` (plus `state.db-wal`
  and `state.db-shm`)
- Review state: `review_queue.json`, `review_state.json`,
  `review_history.json`, `review_ci_rejections.json`, `review-claims/`, and the
  matching SQLite tables
- Claim files, run transcripts, and OCI run directories

`state_backend` selects where state lives: `json` (the default) or `sqlite`.
Flag, exit-code, and JSON-envelope details for every command live in the
[CLI reference](cli.md); this page covers choosing and sequencing them.

## Detect corruption

- `caduceus status` exits `1` on corrupt state or queue, `2` when no state
  exists yet, and `0` otherwise.
- `caduceus status --json` reports `state_corrupt: true` for corrupt JSON
  state. On SQLite it reports a `corrupt_state` or `corrupt_queue` diagnostic
  instead.
- A corrupt review store surfaces `diagnostic: "corrupt_review_state"` on
  `caduceus review --json`.
- A daemon tick that hits corruption fails with a `StateCorrupt` error and a
  non-zero exit.

Corrupt originals are never silently truncated. The recovery path archives a
corrupt `state.json` as `state.json.corrupt-<ts>` before installing anything,
and a state install preserves the prior content as `state.json.bak-<ts>`. Do
not delete `state.db-wal` or `state.db-shm` by hand.

## Recover a stuck entry

Always run a mutating command with `--dry-run` first. The full guard rules
(phase refusals, live-claim refusals, lock behaviour) are defined per command
in the [CLI reference](cli.md); the table below is only the choice between
them.

| Situation | Command |
|---|---|
| Inspect an issue entry | `caduceus queue show owner/repo#N` |
| Retry a terminal issue (same generation) | `caduceus queue reset owner/repo#N` |
| Start a fresh generation for an issue | `caduceus queue reprocess owner/repo#N` |
| Drop an issue queue entry only | `caduceus queue remove owner/repo#N` |
| Inspect a stuck review | `caduceus review show owner/repo PR` |
| Retry a terminal review (same generation) | `caduceus review reset owner/repo PR` |
| Start a fresh review generation | `caduceus review reprocess owner/repo PR` |
| Drop a review (history retained) | `caduceus review remove owner/repo PR` |

Notes that decide real recoveries:

- `reset` returns a `Failed`, `Skipped`, or `NeedsAttention` entry to
  `Queued` in the same generation and clears the retry counter; `reprocess`
  starts a new generation with no backoff. Removing and re-adding a trigger
  label does not clear the retry budget — use `queue reset`.
- `remove` drops only the queue entry (and, for reviews, the per-PR sidecar).
  It never deletes the worktree, remote branch, or pull request.
- If the trigger label is still on an issue, the next poll re-enqueues it
  after a `queue remove`. Remove the label first if that is not wanted.
- A mutation violation (the worker changed tracked or daemon-control files)
  is terminal in `NeedsAttention`; retry cannot fix a contract violation.
  Inspect the preserved worktree through `review show`.
- A known-red head under the default CI gate is durably skipped. A green
  re-run of the same SHA is not auto-admitted: push a new head or have a
  trusted author comment `/caduceus review`. See
  [Auto Review](auto-review.md#ci-gate-limits-v1).
- Unavailable-head-SHA and gone-PR skips are terminal but not
  `NeedsAttention`; the next poll admits a new head when one exists. See
  [Troubleshooting](auto-review.md#stuck-review).

## Migrate-state and rollback

- `--from <path>` imports a legacy v0 state file, or merges entries missing
  from the live state. Idempotent; conflicting entries are skipped, never
  overwritten. This is an import, not a wholesale restore.
- `--to-sqlite` imports the JSON issue queue, metadata, and four review
  sidecars into SQLite and flips `state_backend` to `sqlite` in the config.
  JSON files stay on disk; review tables that already hold rows are skipped.
- `--rebuild-incremental-vacuum` retrofits `auto_vacuum=INCREMENTAL` onto an
  existing SQLite store.
- `--full-vacuum` reclaims the SQLite freelist immediately.

Rollback after `--to-sqlite` is config-side: set `state_backend` back to
`json`; the preserved JSON files are the pre-migration state. After any
`--from` install, the prior `state.json` content is preserved as
`state.json.bak-<ts>`. Verify with `caduceus status --json` before restarting
ticks. Per-mode detail is in the [CLI reference](cli.md).

## Corruption playbooks

Stop the daemon (no tick in flight) before either playbook.

### JSON backend

1. Copy `state.json` and any `state.json.corrupt*` files aside for evidence.
   Do not edit them in place.
2. If a known-good copy of the state file exists, restore that copy while the
   daemon is stopped. There is no CLI command that installs a repaired
   `state.json` wholesale; `migrate-state --from` only merges missing entries
   and refuses conflicts.
3. With no known-good copy, file a bug (below) with the corrupt file attached
   rather than hand-repairing it.
4. Verify `caduceus status --json` reports no corruption, then restart.

### SQLite backend

```bash
sqlite3 <state_dir>/state.db "PRAGMA integrity_check;"
```

1. Stop the daemon and run the integrity check above.
2. Back up before touching anything:
   `sqlite3 <state_dir>/state.db ".backup <state_dir>/state.db.backup-<ts>"`
3. Restore a known-good `state.db.backup-*` copy, or rebuild from a `.dump`
   you trust.
4. Verify `integrity_check` passes and `caduceus status --json` shows no
   corrupt diagnostic, then restart.

With no backup, a fresh store starts empty; issues re-enqueue when their
trigger label is next polled. A store written by a newer caduceus, or at this
binary's stale-schema boundary, is refused at open with guidance naming this
page: upgrade the daemon, or move the state directory aside and reinitialise.

## Backups and retention

The daemon sweeps its own timestamped backups and corruption archives
(`state.json.bak-*`, `state.json.corrupt-*`, `state.db.corrupt-*`,
`state_meta.json.corrupt-*`) and older run artefacts once they pass
`run_retention_days` (default 30 days). Operator-made `state.db.backup-*`
copies are never matched by that sweep. Stale worktrees are reclaimed with
`caduceus worktree-gc`; see the [CLI reference](cli.md).

## When to file a bug

File a bug for a false-positive corruption report, a refused valid recovery,
or misbehaviour after recovery. Attach `caduceus status --json` output, the
daemon log, and a copy of the corrupt archive.

Caution: these artifacts can contain secrets and tokens. Redact them before
attaching anything, and when the state itself is sensitive, prefer a private
reporting channel over a public bug tracker.
