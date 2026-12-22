# Troubleshooting

Start with `<state_dir>/processor.log` and `caduceus status --json` (or
`hermes caduceus logs` / `logs --doctor` / `logs --run <RUN_ID>`).

## Status, doctor, and logs

- `caduceus status --json` — schema `7.8.0` includes issue `phases.*` and
  zero-filled `review_phases`, live workers (including `#pr/N`), and
  tick-in-flight when workers outlast the last completed tick.
- `hermes caduceus doctor` — plugin checks + chained OCI doctor + tick
  freshness (WARN past 5 min, FAIL past 30). TrustedHost → OCI WARN.
  `--json` emits a severity envelope mirroring exit codes 0/1/2.
- `hermes caduceus logs` — wrapper-only: last 50 lines of
  `processor.log` by default (`--follow`, `--tail N`, `--run`,
  `--doctor`). Binary has no log surface.
- Chat: `/caduceus-status` for a compact verdict (same facts, shorter).

Full CLI:
[docs/cli.md](cli.md).

## Install

| Symptom | Fix |
| --- | --- |
| `setup`: rustc not found | Install rustup; ensure `~/.cargo/bin` on PATH for the Hermes user |
| rustc too old | `rustup update` (need 1.97+) |
| Cargo.lock would need updates | Build uses `--locked`; update/commit lockfile, rerun setup |
| Standalone: `worker_command` required | Set it under `caduceus:` — see [Configuration](configuration.md) |

## Auth / polling

| Symptom | Fix |
| --- | --- |
| `last_http_status: 401` | Refresh PAT (Metadata; Contents / Issues / PRs read+write). For Auto Review CI gate also Checks + Commit statuses read |
| Push rejected / auth failed | Configure SSH agent or credential helper — git push is **not** the PAT |
| `next_allowed_poll_at` in future | Rate limit — wait for reset; do not bypass |
| Concurrent tick message | Exit 0 is normal. Exit 1 on lock → check `state_dir` mode 0700 / owner |

## Tickets not claimed

Check cadence (`poll_interval_seconds`), `next_attempt_at`, and `phases.*` in
`status --json`. Label must be canonical `autofix` (or your
`ticket_label_code`). Legacy emoji alone is not enough after upgrade — re-label
issues.

Repeated same failure → read transcript, then `caduceus queue reset owner/repo#N
--dry-run`.

## Auto Review / OCI

| Symptom | Fix |
| --- | --- |
| Config load: Auto Review needs OCI | `executor_mode: oci` + digest-pinned `sandbox:` |
| `doctor` UNAVAILABLE / WARN on TrustedHost | Expected until you switch to OCI |
| Reviews not appearing | `auto_review.enabled`? doctor READY? CI green or absent (`require_ci_pass` default true)? open non-draft PRs? forks need `allow_fork_prs`; check `review_skipped_*` in log |
| Waiting on CI | Look for `review_skipped_ci_pending` — re-evaluated every poll |
| Red CI skipped | `review_skipped_ci_failed` then `review_skipped_already_complete`; push new head or trusted `/caduceus review` |
| 401/403 reading checks | PAT needs Checks + Commit statuses (classic `repo` covers both) |
| Stuck review | `caduceus review show owner/repo PR` — mutation → `NeedsAttention` (retry cannot fix) |
| Review vanished after PR merge | Default `cancel_if_merged: true` — `review_skipped_pr_gone`/`merged`, `review_cancelled_pr_merged`, or `last_publish_error: merged` on `review show`; set `cancel_if_merged: false` to publish on merge |
| Drafts skipped | `draft_pull_requests: true` |
| Forks skipped | list watched **base** repo in `fork_policy.allow_fork_prs` |
| Oversized PR | Diff > 1 MiB → `review_skipped_oversized_pr` |

Full checklist: [Auto Review](auto-review.md) and
[docs/auto-review.md](auto-review.md).

## Worker / bridge

| Symptom | Fix |
| --- | --- |
| Exit 2 missing env | Daemon should supply `CADUCEUS_*`; check log; re-seed bridge for PR path |
| Exit 137 | Hard timeout — raise `worker_timeout_seconds` or fix hang |
| Empty `worker-result.json` | Harness must write valid schema before exit 0 |
| Hang forever | Transcript under `runs/<run_id>.log`; supervisor SIGTERM→SIGKILL |

## Cron

- Fires but nothing: check `processor.log` and that the wrapper calls `caduceus
  run` (not bare `caduceus`).
- Never fires: Hermes gateway / managed cron down.
- Slower cadence: edit cron interval; `poll_interval_seconds` is a floor.

## Corrupt state

`state_corrupt: true` → [State Recovery](state-recovery.md). Do not edit files in
place.

## Public-voice rejection

Outbound text matched `comment_forbidden_strings` (default empty — only
configured substrings). Fix the summary/template; don't fight the filter.

## Review crash semantics (summary)

- Mid-run kill → next tick reconciles OCI + reaps dead claims → re-queue.
- Mid-publish → resume via sticky marker; no duplicate comment.
- Older generation finishing late → history kept; sticky comment stays newer
  generation.
- Terminal skips (mutation / SHA gone / PR gone / oversized) do not burn the
  normal worker retry budget.
- Mutation violation → `NeedsAttention` with preserved worktree; retry cannot
  fix a contract violation.

## Getting help

Include: `caduceus status --json`, log tail, `last_error`, transcript path. No
secrets. File on the project GitHub issues.
