# Migration Guide

Operator guide for moving old Caduceus stores and configs onto the
shipped 3.0 tree: the v2.0.0 Investigation removal, the 3.0 issue-queue
drop, and the 3.0 config cut. Run `caduceus doctor --config-check` for
an authoritative checklist of your config's migration findings before
upgrading; it previews every removed or renamed key without loading
the daemon config.

## Label standardisation

| Label | Role in 3.0 |
| --- | --- |
| `autofix` (or `ticket_label_code`) | Removed with the ticket path (3.0) — nothing polls it |
| `autofix-investigate` | Removed with Investigation (v2.0.0) |
| `autoreview` | Reserved; **inert** — does not gate PR review |

The 3.0 daemon polls no ticket label at all (the `ticket_label_code`
config key fails load). Delete these labels from your repositories, or
leave them — they are inert.

## Upgrading to 3.0 (config cut)

Load hard-fails every removed key, every renamed key, and the top-level
`caduceus:` wrapper heading, with one named message per finding.

- Removed keys include the ticket/issue family (`ticket_label_code`,
  `max_issues_per_tick`, `remove_label_on_completion`,
  `archive_on_retry`, `attic_retention_days`,
  `comment_ignore_patterns`), `git_author_name` / `git_author_email`
  (the review-only daemon commits and pushes nothing as the operator),
  `github_token` (never store tokens in YAML — auth comes from the
  environment or a GitHub App), `executor_mode` and
  `reduced_containment_acknowledged`, `worker_command` and
  `worker_env_allowlist`, and `workdir_base`.
- Renames: `auto_review` → `review` (the block's presence enables
  review; `auto_review.enabled` / `review.enabled` are dropped),
  `worker_instruction` → `review.instruction`,
  `worker_timeout_seconds` → `run_timeout_seconds`, and
  `max_retries_per_issue` → `max_attempts_per_review`.
- The `caduceus:` wrapper heading is cut: flatten the file. Nested
  sections such as `review:`, `sandbox:`, and `github_app:` are
  unchanged.

**`workdir_base`:** the key is removed. Review worktrees live under
`repo_storage_root` (default `<state_dir>/repos`) as
`<repo_storage_root>/worktrees/review/<owner>/<repo>/<run_id>/`;
watched-repo clones default to `~/projects/<owner>/<repo>` (a derived,
non-configurable root). Operators who relied on `workdir_base` to place
clones elsewhere must move or re-clone them.

Configs without an explicit `state_dir` now default to
`~/.local/state/caduceus`; an explicit `state_dir` is unaffected.

Rollback envelope: configs are plain YAML, so keep the pre-upgrade
file and restore it with the prior binary — but the schema bump below
also applies.

## Issue-queue drop and SQLite v13 (point of no return)

The issue queue store was removed in two releases: a stop-use release
made the tick ignore it, and the drop release deleted the store, its
CLI surface, and its migrator arms, and bumped the SQLite schema to
v13, dropping the queue tables:

| Table | Drop release |
| --- | --- |
| `queue_entries`, `claims` | dropped (v13) |
| `circuit_state`, `leases`, `state_meta`, `oci_runs` | keeper |
| `review_queue_entries`, `review_state`, `review_history`, `review_ci_rejections` | keeper |

The `caduceus queue` CLI surface and the `migrate-state --from` JSON
import are deleted with the drop; `caduceus status` no longer reads the
queue tables. JSON-backend fossils `state.json` and the `claims/`
directory are never read and may be deleted; `review-claims/` is keeper
surface and unaffected.

A pre-drop binary refuses a v13 store outright
(`StoreVersionUnsupported`), so this upgrade cannot be rolled back by
downgrading the binary: **back up `state.db` before upgrading past
this release.** In-place downgrade of a live v13 store is not
possible.

Caduceus 3.0 starts clean: its SQLite schema is v1 (no
`checkpoints` table, no migrations), and a pre-3.0 store (schema
v2..=v13) is refused without mutation. Point a 3.0 binary at a fresh
state directory, or move the old `state.db` aside and reinitialise;
JSON review sidecars can still be imported with
`caduceus migrate-state --to-sqlite`.

## Switching the state backend to SQLite

For a config still on `state_backend: json`:

1. **Stop the daemon.**
2. Optional: `caduceus review` so you know what will move.
3. Dry-run, then migrate:
   ```bash
   caduceus migrate-state --to-sqlite --dry-run
   caduceus migrate-state --to-sqlite
   ```
4. Confirm the CLI summary lists the review row counts (queue /
   state / history / CI rejections). Non-empty review tables already
   present in SQLite are skipped and named in the summary.

What moves: `review_queue.json` → `review_queue_entries`,
`review_state.json` → `review_state`,
`review_history.json` → `review_history`,
`review_ci_rejections.json` → `review_ci_rejections`, and
`state_meta.json` → `state_meta`. JSON files remain on disk as
backups; `review-claims/` is shared by both backends and is not
copied. When a config path resolves (`CADUCEUS_CONFIG` or the
standalone default path), the migrator writes
`state_backend: sqlite` atomically.

Rollback: set `state_backend: json` again and restart. Do not delete
the JSON sidecars if you may need them.

## Hermes-root config no longer loaded

`$HERMES_HOME/config.yaml` is no longer a configuration source. Older
installs may keep their `caduceus:` section in that file; move or copy
the section to `~/.config/caduceus/config.yaml` (flattened — see the
config cut above), or point `CADUCEUS_CONFIG` at the existing file.
`caduceus setup` writes a fresh standalone config and leaves an
existing file untouched.

## Legacy context: the v2.0.0 Investigation removal

These steps describe the 2.x-era binary; a 3.0 binary simply treats
the affected rows and files as fossils.

- Pre-upgrade (2.x binary): stop the daemon, note any investigation
  entries (`caduceus queue show`, a 2.x-only surface), and remove the
  `ticket_label_investigation` key from config — it fails load.
- First open after upgrade: startup reconcile terminates non-terminal
  investigation rows to `skipped`, archives them
  (`investigation_archived`, `source=reconcile/startup`), and warns
  via `review_migration_terminated_investigation`. The pass is
  idempotent; already-terminal rows are unchanged.
- Re-filing: investigation findings are not recovered; reopen or
  comment on the issue manually. For PR review, enable the `review:`
  block — see [docs/auto-review.md](auto-review.md).
- The 2.x parse-compat surface for old investigation rows
  (`src/state/queue/legacy_investigation.rs`) was deleted with the
  issue-queue drop; persisted investigation rows are inert fossils.
