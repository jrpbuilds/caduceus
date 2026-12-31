# CLI reference

Every subcommand of the `caduceus` binary, its flags and defaults, and exit
codes. The daemon runs `caduceus run` (single cron tick) or
`caduceus run --loop` under a supervisor (the packaged systemd units use
`--loop`); everything else here is operator tooling.

```text
caduceus [--color <auto|always|never>] <command>
caduceus run [--loop]
caduceus status [--json]
caduceus doctor [--json] [--skip-canary] [--canary-image IMG]
              [--config-check] [--config PATH]
              [--llm-probe] [--record-thinking CLASS]
caduceus worktree-gc [--older-than-days N] [--dry-run]
caduceus worker-run                         # OCI worker mode (env-contract only)
caduceus review                             # list (default)
caduceus review list [<owner/repo>] [--json]
caduceus review show <owner/repo> <pr> [--json]
caduceus review reset <owner/repo> <pr> [--dry-run] [--json]
caduceus review reprocess <owner/repo> <pr> [--dry-run] [--json]
caduceus review remove <owner/repo> <pr> [--dry-run] [--force] [--json]
caduceus review captures [--repo OWNER/REPO] [--pr N] [--sha PREFIX] [--run-id ULID]
                         [--disposition KIND] [--band BAND] [--reason STR] [--limit N] [--json]
caduceus migrate-state --to-sqlite [--dry-run]
caduceus migrate-state --rebuild-incremental-vacuum [--dry-run]
caduceus migrate-state --full-vacuum [--dry-run]
caduceus setup [--dry-run]
caduceus logs [--lines N] [-f|--follow] [--raw]
```

## Conventions

- Bare `caduceus` prints help to stdout and exits `0`; bare `caduceus review` defaults to list.
- Config resolves from `$CADUCEUS_CONFIG` or the canonical `Config::load` chain.
- `--color <auto|always|never>` controls ANSI-16 styling (including `--help`, bare help, and usage
  errors). Under `auto`, `NO_COLOR` (non-empty) or `CLICOLOR=0` disables color and OSC 8 while
  keeping rich TTY layout; `TERM=dumb` forces plain ASCII. Piped stdout keeps plain layout under
  `auto` even with `CLICOLOR_FORCE` (so scripts and `logs | jq` stay intact); `CLICOLOR_FORCE` only
  colors non-layout streams such as stderr logs. Explicit `--color always` enables rich ANSI output
  when piped, while `--json`, `--raw`, and `--generate-man` are always unstyled.
- `--json` emits versioned envelopes: `review/1.0` (`app_version`, `state_dir`, `diagnostic`,
  `payload`) for review commands, and `version` for `status`.
- Exit codes:

| Command | Exit codes |
|---|---|
| `run` | `0` Processed / Idle / Cancelled; `1` Failed. Under `--loop`: transient tick failures retry in-process; only terminal or deterministic local/remote tick errors, or a continuous 60-minute streak of failed ticks, exit `1` |
| `status` | `0` valid state; `1` corrupt state; `2` no state |
| `doctor` | `0`; `1` when the readiness verdict is `Unavailable`, or (`--config-check`) when the config fails to read, parse, or validate. With `--llm-probe`: `0` probe passed, `1` probe failed (see the probe exit table in the doctor section), `2` probe config fault |
| `logs` | `0` on success; `1` on config or log-file error |
| all others | `0` on success; non-zero on error |

## run

Run a single tick: poll GitHub for open PRs, admit at most
`max_reviews_per_tick` new head revisions into the review queue, supervise
workers, finalise results. This is the cron entry point. Success is silent.

`--loop` runs ticks in-process in a single long-lived process instead of
exiting after one tick: iterations are paced by `poll_interval_seconds`,
in-flight reviews carry over across iterations (bounded by the same pool
permits and per-repo cap), and shutdown drains in-flight work under
`drain_timeout_seconds`. Use it under a supervisor instead of a
fresh-process-per-tick cron loop when same-repo reviews should overlap.

A tick that fails transiently (for example a GitHub secondary rate limit,
which the client types as a rate-limit outcome) is logged and the loop
continues to the next paced iteration; only terminal
(refuse-to-operate) or deterministic tick errors (corrupt state, bad
config, GitHub 401) exit immediately; a watched repo answering 404
(renamed/deleted slug or transient GitHub 404) is diagnosed per-repo,
does not stop polling the other watched repos, and does not exit the
process. A continuous 60-minute
streak of failed ticks also exits non-zero — so persistent failures
surface instead of looping forever, at any poll interval. Any
non-error tick outcome resets the streak. Cancellation (SIGINT/SIGTERM)
drains in-flight work and exits `0`.

## status [--json]

Report daemon state: review-queue phase counts (`review_phases`), live
workers (including `#pr/N` review heartbeats with fresh/stale within 90s),
recent errors, and last tick. When workers are live and the current tick has
not finished, human output annotates that finished/outcome describe the last
*completed* tick. `--json` prints the machine-readable report (`version`
currently `1.0.0`); its `readiness` map carries `worker` and `provider`,
both unconditionally `not-applicable` (the keys are retained for schema
stability). Exits `2` when no state exists yet, `1` on corrupt state, `0`
otherwise; a corrupt review store only zero-fills `review_phases` and
appends a diagnostic note.

## doctor

With `--config-check`, validate the flat 3.0 YAML syntax and schema and
exit `1` when the file cannot be read, parsed, or validated. It needs no
live GitHub auth or state directory, runs no readiness checks, and writes
no state. `--config PATH` selects the file to check (default: the
standard load chain). Unknown fields fail under `deny_unknown_fields`,
so a removed or renamed 2.x key or the `caduceus:` wrapper is reported as
an `unknown field` error; there is no 2.x migration scan.

`--config-check` also prints live advisories from the LLM environment
(advisory only — the exit code is unchanged): `CADUCEUS_LLM_MODEL` unset
under the in-process engine, a cleartext-HTTP warning when
`CADUCEUS_LLM_BASE_URL` is `http://` and an API key is configured
(loopback/LAN/public wording), the egress origin of review content, and a
verifier model that resolves to the finder model.

Which `http://` base-URL hosts are allowed: the doctor advisory above
fires only when an API key is configured; the engine-entry refusal in the
last row applies whether or not a key is set, and the same validation
runs at config load for `sandbox.base_url`:

| Host class | `http://` at engine entry | `doctor --config-check` (key set) |
|---|---|---|
| Loopback — `127.0.0.0/8`, `::1`, `localhost` | Allowed | Informational: the key stays on this host |
| Private/link-local — `10.0.0.0/8`, `172.16.0.0/12`, `192.168.0.0/16`, `169.254.0.0/16`, `fe80::/10`, `fc00::/7`; single-label hostnames (no dot, e.g. `litellm-proxy`); `.local`, `.lan`, `.internal`, `.home` suffixes | Allowed | Warns: the key and review content traverse the LAN unencrypted |
| Any other (public) host | **Refused** — terminal config error; use `https://` | Warns: the in-process engine will refuse this base URL |

`https://` is allowed for any host; any other scheme is refused.
Base URLs carrying userinfo, a query or fragment, or a path ending
in `/chat/completions` are refused as malformed (the value must be
the gateway base, not the endpoint itself). An unset
`CADUCEUS_LLM_BASE_URL` with `review.engine: in_process` fails
terminally at engine entry — there is no silent default endpoint.

With `--llm-probe`, actively probe the configured LLM gateway and
model(s) and persist capability rows to
`<state_dir>/llm-capabilities.json` (mode 0600, atomic replace) for
later ticks. The probe sends synthetic tiny-schema requests only —
never repo or diff content — walks the structured-output tiers
(strict → non-strict → json_object) judging each by typed decode,
checks auto/forced tool calling and `high` effort acceptance, and
budgets **attempts = actual HTTP sends** (retries and downgrade
resends included), capped at 24 sends per model; hitting the cap
aborts that model's matrix with a partial row still written. It
requires `review.engine: in_process` and conflicts with
`--config-check`, `--skip-canary`, and `--canary-image`. It does not
run readiness or the canary and writes no informational doctor
report; the plain readiness doctor never reads the capabilities
file. `--record-thinking CLASS`
(`safe`, `needs_preservation`, `silent_off`, `incompatible`,
`n_a_thinking`) additionally deposits a manually determined
thinking-mode class into the rows written by this run. Rotating the API key
orphans existing rows by design (rows are keyed by a key
fingerprint); re-run the probe after rotation. Probe exit codes:

| Exit | Condition | Row written? |
|---|---|---|
| `0` | Probe completed; a structured tier passed and tools are usable (a higher-tier FAIL-DROP is recorded with `diagnostic: fail_drop`) | Yes |
| `1` | Tools unusable, every structured tier failed loudly (`diagnostic: all_structured_fail_loud`), serving-tier FAIL-DROP with no passing lower tier, gateway unreachable, any `401`, or the row could not be persisted (`diagnostic: record_write_failed`). Diagnostic precedence: `llm_unavailable` > serving-tier `fail_drop` > `tools_unusable` > `all_structured_fail_loud` > higher-tier `fail_drop`; `record_write_failed` overrides all | Yes, except unreachable / any-`401` models (no row written for that model; verdicts from the same run are discarded and any incumbent row is left untouched) |
| `2` | In-probe config fault: missing model or base URL, blank/invalid base URL (userinfo/query/fragment, bad scheme), or engine not in-process. Zero sends are made | No |

Clap usage errors (unknown flags or values) also exit `2`, without
the JSON envelope; they are not probe config faults. Config-load
failures before the probe starts keep the plain doctor exit `1`,
also without the envelope.

Ticks consume the same file: the in-process tick seeds each
configured model's ladder from its persisted row at claim start
(derivation-keyed, so a rotated API key seeds nothing) and
persists live downgrades and suspect strikes coalesced — one
atomic write at claim end, on every exit path after seeding.
Tick flushes merge field-by-field into the stored rows and never
prune other origins' rows; strikes are reset only by a fresh
probe. The strike columns in probe output show the loaded
pre-probe row's counters.

Check live OCI production readiness and print a human summary or JSON. The
optional diagnostic canary runs the real executor path against a pinned image;
skip it with `--skip-canary`, or configure it with `--canary-image` (or the
`CADUCEUS_DOCTOR_CANARY_IMAGE` environment variable). An informational
report is written into the state directory. Exits `1` when the verdict is
`Unavailable`.

## worktree-gc [--older-than-days N] [--dry-run]

Sweep stale worktrees across every watched repository. When
`--older-than-days` is omitted, the threshold is
`worktree_gc_older_than_days` (default 1). `--dry-run` reports eligible
worktrees without removing them. The sweep takes the daemon lock and
refuses to run while another tick holds it. When
`worktree_gc_disabled` is true the command exits without sweeping.

## worker-run

Run one review engine pass in-process from the container
contract env (OCI worker mode). Reads the input
envelope at `CADUCEUS_INPUT_PATH`, runs the engine over the
mirror at `CADUCEUS_REPO_PATH` using `CADUCEUS_SANDBOX_MODEL` /
`CADUCEUS_SANDBOX_BASE_URL` / `CADUCEUS_SANDBOX_VERIFIER_MODEL`
and `CADUCEUS_WORKER_LLM_API_KEY`, and writes the output
envelope to `CADUCEUS_RESULT_PATH`. Takes no flags; missing
env vars or envelope fields fail loudly with the variable or
field named on stderr. See
[docs/auto-review.md](auto-review.md) ("OCI worker mode") for
the contract and the redaction parity delta.

## review / review list [<owner/repo>] [--json]

Bare `caduceus review` is an alias for `review list`. List every review queue
entry as a table (key, phase, attempts, generation, verdict, publication,
run id) with aggregate phase counts (queued, in_progress, done, failed,
skipped, needs_attention) in the header. An optional `owner/repo` filter scopes
both the rows and the counts (case-insensitive match). Read-only: the daemon
lock is never taken and state is never written. `--json` emits the
`review/1.0` envelope with `counts` and the full per-row field set — repo, PR,
base SHA, head SHA, merge base, review state, run id, review generation,
execution attempts, execution status, verdict, last error, reviewed-at,
publication state, publication attempt count, next publication attempt, last
publish error. `execution status` is a derived presentation field (parsed from
the latest same-generation history row's durable `ReviewResult.status`), not a
stored column; `verdict` holds the outcome. An empty queue still prints the
counts header plus `review queue: no entries`. On a corrupt review store the
JSON path emits `diagnostic: "corrupt_review_state"` with a non-zero exit.

## review show <owner/repo> <pr> [--json]

Print full detail for one pull request plus its run history: the queue entry
joined with the per-`(repo, pr)` state row (verdict, reviewed-at, publication
fields including `last_publish_error`) and every history row (run id, head SHA,
generation, completed time, parsed status/verdict/summary). A quiet merge skip
surfaces as `last_publish_error: merged` on a `Done` row. History
`result_json` documents are parsed defensively: current schema versions surface
their parsed fields; older versions surface the raw document with a
`parse_error` and are never back-migrated. A missing entry errors on the human
path and emits a `"no_entry"` diagnostic (non-zero exit) with `--json`.

## review reset <owner/repo> <pr> [--dry-run] [--json]

Return a `Failed`, `Skipped`, or `NeedsAttention` review to `Queued` without
bumping `review_generation` and without touching publication state. Refuses
non-terminal phases and an active claim file. The live path takes the daemon
lock; `--dry-run` is read-only and never takes it. `--json` emits the
`review/1.0` envelope with the reset outcome (`key`, `previous_phase`,
`review_generation`) under the uniform mutation wrapper described below.

## review reprocess <owner/repo> <pr> [--dry-run] [--json]

Create a new generation for a terminal review (`Failed`, `Skipped`,
`NeedsAttention`, or `Done`): bump `review_generation`, re-arm publication
atomically (`Pending`, attempts 0, clear `next_publish_at` /
`last_publish_error`), and move the entry to `Queued`. Refuses `Queued` /
`InProgress` and an active claim file. The live path uses the review
exclusive lock but does not take the daemon lock. `--json`
emits `action: "reprocess"` and `dry_run` with `key`, `previous_generation`,
and `new_generation` (uniform wrapper below).

## review remove <owner/repo> <pr> [--dry-run] [--force] [--json]

Drop every review queue entry for the PR and the per-PR `ReviewState` sidecar.
History rows are retained (audit trail). After removal the PR is eligible again
on the next discovery pass — that is intentional. Refuses `InProgress` by
default; `--force` relaxes the phase guard only. An active claim file is always
refused. Never touches worktrees, fork quarantine, remote branches, or PRs
(those belong to the reaper / `worktree-gc`). The live path takes the daemon
lock; `--dry-run` mirrors the same guards read-only. `--json` emits a
`ReviewRemoveOutcome`-shaped payload (`key`, `phase`, `dropped_state`,
`removed_queue_keys`) under the uniform mutation wrapper described below.

All three mutation commands share one `--json` payload shape in both modes:
`action` (`"reset"` / `"reprocess"` / `"remove"`) and boolean `dry_run`
alongside the outcome fields (key order is not significant). A dry-run
payload and its live counterpart
differ only in `dry_run` (and in predicted vs applied values where the
command reports them), so scripts can key off `action`/`dry_run` without
tracking how the command was invoked.

Review CLI field semantics and sticky-comment behaviour are covered in
[docs/auto-review.md](auto-review.md); module map in
[docs/architecture/auto-review.md](architecture/auto-review.md).

## review captures [filters...] [--json]

Query persisted per-run capture records under `<state_dir>/capture/run-*.json`
without taking the daemon lock. Unreadable or corrupt capture files are skipped
and counted in `unreadable_files`; records scan newest-first by ULID.

Flags: `--repo <owner/repo>` (case-insensitive; pre-stamp schema-1 captures
carry no `repository` field, so filter those with `--pr` or `--sha`), `--pr <N>`,
`--sha <prefix>` (head SHA prefix), `--run-id <ulid>` (matches capture `run_id`
or queue claim `review_run_id`), `--disposition <all|persisted|dropped|finder_drop>`
(default `all`), `--band <all|high|mid|low>` (default `all`; `high` ≥70, `mid`
40–69, `low` <40 from `final_confidence` → `persisted_confidence` →
`finder_confidence` on rows and `confidence` on `finder_drop`), `--reason <str>`
(gate or drop reason), `--limit <N>`, and `--json` (emits the `review/1.0`
envelope carrying run/disposition counts and reconstructed candidates with
absorbed members).

`--limit <N>` caps returned rows only: counts and `total_matched` cover every match and
`truncated` is set. `--sha` and `--reason` match case-insensitively.

## migrate-state --to-sqlite [--dry-run]

Migrate the JSON review state files (`review_queue.json`,
`review_state.json`, `review_history.json`, `review_ci_rejections.json`)
and `state_meta.json` into the SQLite state store, and write
`state_backend: sqlite` back to the config file the daemon loads. JSON files
are preserved alongside the SQLite store; rollback is config-side. Review
tables that already contain rows are skipped so a later re-run cannot
overwrite newer SQLite data from leftover JSON backups. `review-claims/`
stays on disk for both backends.

Exactly one migrate-state mode is required (`--to-sqlite`,
`--rebuild-incremental-vacuum`, or `--full-vacuum`); the three mode flags
are mutually exclusive, and `--dry-run` applies to whichever is chosen.

## migrate-state --rebuild-incremental-vacuum [--dry-run]

Retrofit `auto_vacuum=INCREMENTAL` onto an existing SQLite store via a
verified `VACUUM INTO` rebuild: every user table's row count and a
`quick_check` are compared before and after the swap, the prior
database is preserved as `state.db.backup-<ts>.<pid>.pre-vacuum` (the backup
class retention never prunes), and a failed install — including the
post-install verification — restores it. Afterwards the tick's
incremental vacuum returns pages freed by retention
deletions to the operating system instead of leaving them on the
freelist. Refuses to run while a tick holds the scheduler leadership
lock, a loop process holds `loop.lock`, or `daemon.lock` is held.
`--dry-run` reports the current
`auto_vacuum` mode without changing anything. A store that already
uses `INCREMENTAL` is reported as current.

## migrate-state --full-vacuum [--dry-run]

Run a full in-place `VACUUM` (plus `PRAGMA optimize`) now, reclaiming
the entire freelist immediately on any `auto_vacuum` mode. Same lock
requirements as `--rebuild-incremental-vacuum`; reports database size
and freelist pages before and after. `--dry-run` reports the current
sizes without vacuuming. For steady-state operation prefer the
incremental retrofit above and let the tick rhythm reclaim pages
gradually.

## setup [--dry-run]

Generate minimal non-secret configuration. Writes the standalone config
under `~/.config/caduceus/config.yaml`; refuses when `$CADUCEUS_CONFIG` is
set, and leaves an existing file untouched. `--dry-run` prints the planned
action without writing.

## logs [--lines N] [-f|--follow] [--raw]

Print the last `N` lines (default 100) of `log_path` (default `<state_dir>/processor.log`).
`-f`/`--follow` streams appended lines until Ctrl-C. On an interactive TTY without `--raw`, JSON
log lines are pretty-printed with dim timestamps, level badges, and wrapping; `--raw` or piped
stdout (even with `CLICOLOR_FORCE=1`, unless `--color always` is passed) emits raw NDJSON verbatim
for `jq`. Exits `1` on config or read error. The companion `tick_freshness` check lives on
`doctor --json` (stale at 1800s+).
