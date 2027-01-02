# Operations

Running and troubleshooting the review-only daemon. Flag and exit-code
detail lives in the [CLI reference](cli.md); every key mentioned here is
explained in [configuration.md](configuration.md).

## The tick

Each `caduceus run` tick discovers open pull requests on the watched repos,
admits new head revisions (bounded by `max_reviews_per_tick` and the CI
gate), executes admitted reviews — in-process over the bare mirror, or as
`caduceus worker-run` inside the OCI sandbox — publishes the sticky
comment and advisory check run, and finalizes. Polling is pull-only; there
is no webhook or HTTP surface.

Exit contract: `0` for processed, idle, concurrent, cadence-gated,
rate-limited, or cancelled ticks; `1` for failed, configuration, corruption,
or unrecovered pipeline failures. Overlapping schedules do not duplicate
work — a tick holds `scheduler.lock` for its whole run (a contended tick
exits `0` as concurrent, and vacuum/migration refuse while it is held; a
long-lived loop also holds `loop.lock` between iterations),
`daemon.lock` guards brief recovery/GC/vacuum passes, `publish.lock` plus
an atomic publication CAS serialize sticky-comment finalization, per-run
`lifecycle.lock` flocks protect active OCI containers from peer startup
reconciliation, and per-target leases (`worker_lease_ttl_seconds`) prevent
duplicate review runs. `CadenceGate` paces successive ticks from
`last_tick_finished`; prefer `caduceus run --loop` (or wrap cron in
`flock -n`) for strict single-process pacing. SIGINT/SIGTERM drain in-flight reviews
(`drain_timeout_seconds`, default 30) and exit `0`. A crash mid-tick leaves
no orphan: stale claims are reaped (`stale_run_hours`) and OCI containers
reconciled on later ticks.

## Start and stop

The packaged units run `caduceus run --loop` with `Restart=on-failure` —
see [install.md](install.md) for the layout.

```bash
sudo systemctl enable --now caduceus    # system unit (RPM/deb)
systemctl --user enable --now caduceus  # user unit
sudo systemctl restart caduceus         # or: systemctl --user restart caduceus
journalctl -u caduceus -f               # or: journalctl --user -u caduceus -f
```

`--loop` keeps one process and carries in-flight reviews across iterations,
paced by `poll_interval_seconds`; transient tick failures warn and
continue, while terminal errors or a 60-minute streak of failed ticks exit
non-zero for the supervisor. Without systemd, prefer `caduceus run --loop`
under a supervisor (or wrap cron `caduceus run` with `flock -n`) for strict
single-process pacing; bare overlapping cron ticks remain duplicate-safe via
per-target leases, `publish.lock` + CAS, per-run `lifecycle.lock`, and
`CadenceGate`.

## Observe

| Command | What it shows |
|---|---|
| `caduceus status` | Review-queue phases, live workers, recent errors, last tick. |
| `caduceus status --json` | Machine report; exit `1` corrupt, `2` no state yet. |
| `caduceus review` | Queue table with aggregate phase counts. |
| `caduceus review show owner/repo PR` | One PR: state, verdict, history, publication fields. |
| `caduceus logs --follow` | Tail `<state_dir>/processor.log` (rotates at 10 MiB, keeps 5). |
| `caduceus doctor` | OCI readiness verdict and diagnostics. |
| `caduceus doctor --config-check` | Validate the flat 3.0 config and print LLM/engine advisories; exit `1` if invalid. |
| `caduceus doctor --llm-probe` | Live probe of the configured LLM gateway and models. |

`doctor` also writes an informational report into the state directory and
reports tick freshness (stale at 1800s without a tick) as an advisory. With
a `github_app:` block it mints an installation token to prove the
credentials; with no `sandbox:` section (in-process engine) plain `doctor`
reports `Unavailable` — verify that path with `--config-check` and
`--llm-probe`.

## Maintenance

- `caduceus worktree-gc [--older-than-days N] [--dry-run]` sweeps stale
  legacy and review worktrees; omitting the flag uses
  `worktree_gc_older_than_days` (default 1). It takes the daemon lock
  and refuses while a tick runs. The tick also sweeps review
  worktrees automatically at that same age;
  `worktree_gc_disabled: true` turns both the tick sweep and the
  manual command off.
- Retention sweeps run on the tick: `run_retention_days` (default 30)
  removes old run artifacts, expired CI rejections, and the daemon's
  timestamped backups; `review_history_retention_days` (default 90)
  prunes history rows, always keeping the newest per
  `(repo, pr, head_sha)`. Byte ceilings bound `runs/`, `capture/`, and
  `oci-runs/`.
- `caduceus migrate-state --to-sqlite` moves the review store into
  `state.db`; `--rebuild-incremental-vacuum` and `--full-vacuum` reclaim
  SQLite space. Sequencing and rollback are in [recovery.md](recovery.md).

## Common failure modes

| Symptom | First check |
|---|---|
| GitHub `401` | Credentials. `doctor` mints the App token; chain below. |
| No reviews admitted | `review:` block? Open non-draft PRs? Red CI skipped. |
| Fork PR skipped | `fork_policy` is off by default; list the base repo. |
| Verdict not published | `review show`: `last_publish_error` names the cause. |
| Engine fails terminally | LLM env set? `https` for public hosts. `doctor --llm-probe`. |
| OCI review fails | `doctor` readiness verdict; digest-pinned image pulled. |
| Config refused at load | `doctor --config-check` reports the syntax/schema error (`unknown field`). |
| Poll rate-limited | Logged; retried after the reset. A repo 404 is skipped. |
| Corrupt state | Stop the daemon; see [recovery.md](recovery.md). |

- A `401` with no `github_app:` block means the static chain
  (`CADUCEUS_GITHUB_TOKEN` → `GITHUB_TOKEN` → `gh auth token`) resolved
  nothing usable.
- `last_publish_error: merged` on a `Done` row is the default
  `cancel_if_merged` behaviour, not a failure.
- A red-CI head is skipped (default `require_ci_pass`). Later polls
  re-check the recorded rejection after a 2/5/15/30 minute failure
  backoff — or sooner when PR `updated_at` advances under healthy
  quota: once the same SHA's CI is no longer failing it is
  auto-admitted — no new head or `/caduceus review` comment is needed.
  Closed, merged, superseded, and aged rejections are pruned
  automatically.

Terminal reviews that need a nudge: `caduceus review reset` retries the
same generation, `review reprocess` starts a fresh one, `review remove`
drops the entry (history retained) — always `--dry-run` first. A mutation
violation lands in `NeedsAttention` and cannot be fixed by retrying.

## FAQ

- Is the verdict authoritative? No — reviews are advisory. There is no
  auto-merge; humans merge.
- Webhooks? No. The daemon polls GitHub on `poll_interval_seconds`.
- Labels? Reviews need no label; the `autoreview` label is reserved and
  inert.
- Database? Local files under `state_dir`; JSON by default, SQLite via
  `migrate-state --to-sqlite`.
- Windows? Not supported. The release binary is Linux x86_64; macOS builds
  are CI-tested.
- Dry run? `dry_run: true` or `CADUCEUS_DRY_RUN=1` skips PR discovery,
  rerun listening, review dispatch, and publication completely; the
  tick still exercises config, auth, and repo discovery.
- Two daemons? Keep watched repos disjoint: the scheduler lock serializes
  per `state_dir` only, so two state dirs (or hosts) watching the same
  repos double-review.
- Secrets in the review container? No GitHub credential — and no host
  `CADUCEUS_LLM_*` variable — enters the OCI container; the daemon
  performs all GitHub I/O itself. The exception is the binary worker's
  LLM key, required for `caduceus worker-run`:
  `sandbox.pass_env: [CADUCEUS_WORKER_LLM_API_KEY]` (an unset value
  copies the host `CADUCEUS_LLM_API_KEY` from the daemon env), beside
  `sandbox.model` and `sandbox.base_url`.

Command and exit-code reference: [cli.md](cli.md). Installing:
[install.md](install.md). Keys: [configuration.md](configuration.md).
State repair: [recovery.md](recovery.md).
