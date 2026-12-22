# State Recovery

**Never hand-edit** state, claims, or transcripts. Use CLI only so locks and
atomic writes hold. That includes:

- Issue queue: `state.json`, `state_meta.json`, `state.db` (+ WAL/SHM)
- Review era: `review_queue.json`, `review_state.json`,
  `review_history.json`, `review_ci_rejections.json`, `review-claims/`,
  `review.lock` (and the matching SQLite tables)
- Claim files, run transcripts, OCI run dirs

Backends: JSON (default) or SQLite (`caduceus migrate-state --to-sqlite`).

## Detect corruption

- `caduceus status --json` — JSON: `state_corrupt: true`. SQLite: `diagnostic`
  of `corrupt_state` / `corrupt_queue`. Corrupt review store may surface
  `diagnostic: "corrupt_review_state"` on `review … --json`.
- Daemon stderr: `StateCorrupt`, non-zero exit.
- Marker: `state.json.corrupt` (JSON). Daemon refuses GitHub API while present.

Corrupt originals are preserved / archived; never silently truncated.

## Operator commands (preferred)

```bash
caduceus queue show [owner/repo#N] [--json]
caduceus queue reset owner/repo#N [--dry-run] [--force-finalization-reset]
caduceus queue reprocess owner/repo#N [--dry-run]
caduceus queue remove owner/repo#N [--dry-run] [--force]

caduceus review status [owner/repo] [--json]
caduceus review list [--json]
caduceus review show owner/repo PR [--json]

caduceus migrate-state --from <path> [--dry-run]
caduceus migrate-state --to-sqlite [--dry-run]
caduceus worktree-gc [--older-than-days N] [--dry-run]
```

| Situation | Command |
| --- | --- |
| Inspect ticket | `queue show owner/repo#N` |
| Retry Failed/Skipped (keep checkpoint) | `queue reset …` |
| Fresh generation | `queue reprocess …` |
| Drop queue row only | `queue remove …` (never deletes remote PR/branch) |
| Stuck review | `review show owner/repo PR` |
| Stale worktrees | `worktree-gc` |
| Import legacy JSON / switch SQLite | `migrate-state` |

Always `--dry-run` first. Removing/re-adding the trigger label does **not**
clear the worker retry budget — use `queue reset`.

### Review terminal states

- **CI rejection** — a red head under `require_ci_pass` is recorded in
  `review_ci_rejections`. Later polls skip without another CI call until a
  **new head** or a trusted `/caduceus review`.
- **Mutation violation** — worker changed tracked files or daemon control
  files → `NeedsAttention`. Retry cannot fix a contract violation; inspect
  the preserved worktree via `review show`.
- **Oversized / SHA gone / PR gone** — terminal skips; do not burn the
  normal worker retry budget. Next poll admits a new head when applicable.

## JSON → SQLite warning

`caduceus migrate-state --to-sqlite` imports the issue queue,
`state_meta.json`, and the four review sidecars
(`review_queue.json`, `review_state.json`, `review_history.json`,
`review_ci_rejections.json`) into empty SQLite tables. Non-empty review
tables are skipped so an existing SQLite review store is not overwritten.
JSON files stay on disk as backups. `review-claims/` stays shared across
backends.

## JSON corruption playbook

1. Stop the daemon (cron / manual ticks).
2. Note marker `state.json.corrupt` and archive `state.json.corrupt-<ts>`.
3. Prefer `caduceus migrate-state --from <known-good.json> --dry-run`, then
   without `--dry-run`, over hand-repair.
4. Verify: `caduceus status --json` → `state_corrupt: false`.
5. Restart.

Do not call library APIs from ad-hoc scripts as the primary path; operators
should stay on the CLI.

## SQLite corruption playbook

```bash
sqlite3 $STATE_DIR/state.db "PRAGMA integrity_check;"
```

1. Stop the daemon.
2. Backup: `sqlite3 $STATE_DIR/state.db ".backup
   $STATE_DIR/state.db.backup-$(date +%s)"`.
3. Restore a known-good backup, or rebuild from `.dump` if you know what you are
   doing.
4. Verify open succeeds (no corrupt diagnostic).
5. Restart.

No backup + fresh store = queue gone; re-add trigger labels to re-enqueue.
Schema-10 stores (including the CI-rejection table) will not open on an
older binary.

## Housekeeping

- Daemon sweeps backups / run artefacts older than `run_retention_days` (default
  30). Operator-made `state.db.backup-*` are not auto-pruned.
- Do not delete `state.db-wal` / `state.db-shm` by hand.

## When to file a bug

False-positive corrupt detection, refused valid recovery, or post-recovery tick
misbehaviour — attach archives / status JSON / tick log, no secrets.
