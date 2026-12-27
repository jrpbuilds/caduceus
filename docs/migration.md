# Migration Guide

Caduceus 3.0 is a clean-slate release: nothing from a 2.x install is
carried forward in place. Start a fresh `state_dir`, write a fresh flat
YAML config, and validate it with `caduceus doctor --config-check`.

## Upgrade checklist

1. Stop the daemon and back up the whole old `state_dir`.
2. Point 3.0 at a fresh, empty `state_dir`. The default is
   `~/.local/state/caduceus`; an explicit `state_dir` is honoured. If you
   reuse the old path, move the entire old directory aside first — see
   [Fresh state directory](#fresh-state-directory).
3. Write a fresh flat 3.0 config — see [configuration.md](configuration.md).
4. Validate it:
   ```bash
   caduceus doctor --config-check
   caduceus doctor --llm-probe
   ```
5. Start the daemon (`caduceus run --loop`). Open reviews are rediscovered
   from GitHub on the first ticks.

There is no 2.x key-mapping scanner and no conversion tool. Rollback is
stopping 3.0, restoring the whole pre-upgrade `state_dir` backup, config,
and 2.x binary.

## Fresh state directory

The 3.0 SQLite schema is v1 with no migrations and no `checkpoints`
table. A 3.0 binary refuses any pre-3.0 store without mutating it:

| Store found in `state_dir` | 3.0 behaviour |
| --- | --- |
| `state.db` at schema v2..=v13 | Refused, file untouched |
| Legacy v1 `state.db` with `queue_entries`, `claims`, `checkpoints`, or `circuit_breakers` | Refused, file untouched |
| `state.json`, `claims/` | Inert fossils; never read, safe to delete |
| `review-claims/` and review JSON sidecars | Current surface |

A pre-3.0 binary cannot safely open a 3.0 v1 store either, so a
downgrade needs the pre-upgrade `state_dir` backup. Move the old
`state_dir` aside rather than deleting it until the new daemon is stable.

> [!WARNING]
> Moving only `state.db` aside inside an existing pre-3.0 `state_dir` is
> not enough. A pre-3.0 `<state_dir>/capture/SCHEMA` (`2..=17`) makes the
> 3.0 v1 capture writer refuse every capture write (`future_capture_schema`).
> It never self-heals: retention prunes only `run-*.json`, not
> `capture/SCHEMA`. Move or clear the entire old `state_dir`, including
> `capture/`, and start 3.0 with an empty one.

The `caduceus queue` CLI, the `migrate-state --from` JSON import, and the
queue sections of `caduceus status` no longer exist.

## Flat 3.0 config

Flat YAML is the only config format, and the config rejects unknown
fields (`deny_unknown_fields`). A file that still carries a removed or
renamed 2.x key — or the top-level `caduceus:` wrapper — fails load with
serde's `unknown field` error (`github_token` in YAML fails with a
dedicated error directing you to `CADUCEUS_GITHUB_TOKEN` or
`github_app:`). Write the file fresh from
[configuration.md](configuration.md) instead of patching a 2.x file.

2.x shapes that no longer load:

- The top-level `caduceus:` wrapper heading. Flatten the file; nested
  `review:`, `sandbox:`, and `github_app:` sections keep their shape.
- Ticket and issue keys: `ticket_label_code`, `max_issues_per_tick`,
  `remove_label_on_completion`, `archive_on_retry`, `attic_retention_days`,
  `comment_ignore_patterns`.
- Executor keys: `executor_mode`, `reduced_containment_acknowledged`,
  `worker_command`, `worker_env_allowlist`.
- Identity and paths: `git_author_name`, `git_author_email`,
  `github_token` (auth comes from `CADUCEUS_GITHUB_TOKEN` or a
  `github_app:` block), and `workdir_base`.
- Old names: `auto_review` is `review` (its presence enables review; there
  is no `enabled` key), `worker_instruction` is `review.instruction`,
  `worker_timeout_seconds` is `run_timeout_seconds`, and
  `max_retries_per_issue` is `max_attempts_per_review`.

Review worktrees live under `repo_storage_root` (default
`<state_dir>/repos`) as
`<repo_storage_root>/worktrees/review/<owner>/<repo>/<run_id>/`.
Watched-repo clones default to `~/projects/<owner>/<repo>`, a derived
root the config cannot move. Move or re-clone clones that `workdir_base`
used to place elsewhere.

`$HERMES_HOME/config.yaml` is no longer a configuration source. Copy its
settings, flattened, into `~/.config/caduceus/config.yaml`, or point
`CADUCEUS_CONFIG` at the file. `caduceus setup` writes a fresh standalone
config and leaves an existing file untouched.

## Validate with `doctor --config-check`

`caduceus doctor --config-check` checks the flat YAML syntax and schema
without loading the daemon config, so it needs no live GitHub auth and no
state directory. It also prints live advisories for the LLM and engine
environment: `CADUCEUS_LLM_MODEL` unset, cleartext `http://` base URL with
an API key, the egress origin, and a verifier model equal to the finder.
Details are in [cli.md](cli.md#doctor).

## Labels

| Label | Role in 3.0 |
| --- | --- |
| `autofix`, `autofix-investigate` | Removed; nothing polls them |
| `autoreview` | Reserved and inert; does not gate PR review |

Delete these labels from your repositories, or leave them — they are
inert.

## JSON review sidecars to SQLite

Only for a config still on `state_backend: json` that you want on
SQLite. Review sidecars can be imported into a fresh v1 store:

1. **Stop the daemon.**
2. Optional: `caduceus review` so you know what will move.
3. Dry-run, then migrate:
   ```bash
   caduceus migrate-state --to-sqlite --dry-run
   caduceus migrate-state --to-sqlite
   ```
4. Confirm the CLI summary lists the review row counts (queue / state /
   history / CI rejections). Non-empty review tables already present in
   SQLite are skipped and named in the summary.

What moves: `review_queue.json` → `review_queue_entries`,
`review_state.json` → `review_state`, `review_history.json` →
`review_history`, `review_ci_rejections.json` → `review_ci_rejections`,
and `state_meta.json` → `state_meta`. JSON files remain on disk as
backups; `review-claims/` is shared by both backends and is not copied.
When a config path resolves (`CADUCEUS_CONFIG` or the standalone default
path), the migrator writes `state_backend: sqlite` atomically.

Rollback: set `state_backend: json` again and restart. Keep the JSON
sidecars until the SQLite store has proven stable.

## Schema versions

Persisted and CLI schema versions all restart at their first value:

| Surface | 3.0 value |
| --- | --- |
| SQLite store | `1` |
| Capture records, pricing cache, prep bundle, heartbeat file | `1` |
| `status --json` | `"1.0.0"` |
| `review --json` | `"review/1.0"` |

Consumers that matched on older values must accept these. Release-level
detail is in [release-notes.md](release-notes.md).
