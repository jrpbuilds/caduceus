# CLI reference

Every subcommand of the `caduceus` binary, its flags and defaults, exit codes,
and the `hermes caduceus` wrapper surface. The daemon is driven by a cron job
that runs `caduceus run`; everything else here is operator tooling.

```text
caduceus run [--loop]
caduceus status [--json]
caduceus doctor [--json] [--skip-canary] [--canary-image IMG]
              [--config-check] [--config PATH]
              [--llm-probe] [--record-thinking CLASS]
caduceus worktree-gc [--older-than-days N] [--dry-run]
caduceus worker-run                         # OCI worker mode (env-contract only)
caduceus queue                              # list (default)
caduceus queue show [<owner/repo#n>] [--json]
caduceus queue reset <owner/repo#n> [--dry-run] [--json]
              [--force-finalization-reset]
caduceus queue reprocess <owner/repo#n> [--dry-run] [--json]
caduceus queue remove <owner/repo#n> [--dry-run] [--force] [--json]
caduceus review                             # list (default)
caduceus review list [<owner/repo>] [--json]
caduceus review show <owner/repo> <pr> [--json]
caduceus review reset <owner/repo> <pr> [--dry-run] [--json]
caduceus review reprocess <owner/repo> <pr> [--dry-run] [--json]
caduceus review remove <owner/repo> <pr> [--dry-run] [--force] [--json]
caduceus migrate-state --from <path> [--dry-run]
caduceus migrate-state --to-sqlite [--dry-run]
caduceus migrate-state --rebuild-incremental-vacuum [--dry-run]
caduceus migrate-state --full-vacuum [--dry-run]
caduceus setup [--dry-run]
```

## Conventions

- A bare `caduceus` invocation prints the help to stdout and exits 0
  (git-style); it never runs a tick.
- Every subcommand resolves its configuration from `$CADUCEUS_CONFIG` when set,
  falling back to the canonical resolution chain (`Config::load`).
- `--json` output is a versioned envelope: the queue commands emit `schema:
  "queue/1.0"` with `app_version`, `state_dir`, `diagnostic`, and `payload`
  fields; the review commands emit `schema: "review/1.2"`; `status` emits its
  own `version` field.
- Bare `caduceus queue` and `caduceus review` default to list (symmetric).
- Exit codes:

| Command | Exit codes |
|---|---|
| `run` | `0` Processed / Idle / Cancelled; `1` Failed. Under `--loop`: transient tick failures retry in-process; only terminal or deterministic local/remote tick errors, or a continuous 60-minute streak of failed ticks, exit `1` |
| `status` | `0` valid state; `1` corrupt state or queue; `2` no state |
| `doctor` | `0`; `1` when the readiness verdict is `Unavailable`, or (`--config-check`) when 3.0 migration findings exist. With `--llm-probe`: `0` probe passed, `1` probe failed (see the probe exit table in the doctor section), `2` probe config fault |
| all others | `0` on success; non-zero on error |

## run

Run a single tick: poll GitHub, claim at most `max_issues_per_tick` entries,
supervise workers, finalise results. This is the cron entry point. Success is
silent.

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

Report daemon state: issue-queue phase counts, **review-queue phase counts**
(`review_phases`), live workers (including `#pr/N` review heartbeats with
fresh/stale within 90s), recent errors, and last tick. When workers are live
and the current tick has not finished, human output annotates that
finished/outcome describe the last *completed* tick. `--json` prints the
machine-readable report (`version` currently `7.9.0`). Hermes
`/caduceus-status` renders the same facts in a compact chat summary. Exits
`2` when no state exists yet, `1` on corrupt state or queue, `0` otherwise.

## doctor [--json] [--skip-canary] [--canary-image IMG] [--canary-command CMD] [--config-check] [--config PATH] [--llm-probe] [--record-thinking CLASS]

With `--config-check`, preview Caduceus 3.0 config migration issues (keys
3.0 removes or renames) as a checklist and exit `1` when findings exist,
without loading the daemon config, running readiness checks, or writing
state. `--config PATH` selects the file to check (default: the standard
load chain). This is a preview only — valid 2.x configs still load
unchanged. `--config-check` also prints a cleartext-HTTP advisory
warning when `CADUCEUS_LLM_BASE_URL` is `http://` and an API key is
configured (loopback/LAN/public wording; advisory only — the exit
code is unchanged).

Which `http://` base-URL hosts are allowed follows the B10 host
matrix. The doctor advisory above fires only when an API key is
configured; the engine-entry refusal in the last column applies
whether or not a key is set, and the same validation runs at config
load for `sandbox.base_url`:

| Host class | `http://` at engine entry | `doctor --config-check` (key set) |
|---|---|---|
| Loopback — `127.0.0.0/8`, `::1`, `localhost` | Allowed | Informational: the key stays on this host |
| Private/link-local — `10.0.0.0/8`, `172.16.0.0/12`, `192.168.0.0/16`, `169.254.0.0/16`, `fe80::/10`, `fc00::/7`; single-label hostnames (no dot, e.g. `litellm-proxy`); `.local`, `.lan`, `.internal`, `.home` suffixes | Allowed | Warns: the key and review content traverse the LAN unencrypted |
| Any other (public) host | **Refused** — terminal config error; use `https://` | Warns: the in-process engine will refuse this base URL |

`https://` is allowed for any host; any other scheme is refused.
Base URLs carrying userinfo, a query or fragment, or a path ending
in `/chat/completions` are refused as malformed (the value must be
the gateway base, not the endpoint itself). An unset
`CADUCEUS_LLM_BASE_URL` with `auto_review.engine: in_process` fails
terminally at engine entry — there is no silent default endpoint
(B10).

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
requires `auto_review.engine: in_process` and conflicts with
`--config-check`, `--skip-canary`, `--canary-image`, and
`--canary-command`. It does not run readiness or the canary and
writes no informational doctor report; the plain readiness doctor
never reads the capabilities file. `--record-thinking CLASS`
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
skip it with `--skip-canary`, or configure it with `--canary-image` +
`--canary-command` (or the `CADUCEUS_DOCTOR_CANARY_IMAGE` /
`CADUCEUS_DOCTOR_CANARY_COMMAND` environment variables). An informational report
is written into the state directory. Exits `1` when the verdict is
`Unavailable`.

## worktree-gc [--older-than-days N] [--dry-run]

Sweep stale worktrees across every watched repository, defaulting to an age
threshold of 30 days. `--dry-run` reports eligible worktrees without removing
them. The sweep takes the daemon lock and refuses to run while another tick
holds it.

## worker-run

Run one review engine pass in-process from the container
contract env (OCI worker mode, slice 2/5). Reads the input
envelope at `CADUCEUS_INPUT_PATH`, runs the engine over the
mirror at `CADUCEUS_REPO_PATH` using `CADUCEUS_SANDBOX_MODEL` /
`CADUCEUS_SANDBOX_BASE_URL` / `CADUCEUS_SANDBOX_VERIFIER_MODEL`
and `CADUCEUS_WORKER_LLM_API_KEY`, and writes the output
envelope to `CADUCEUS_RESULT_PATH`. Takes no flags; missing
env vars or envelope fields fail loudly with the variable or
field named on stderr. See `docs/auto-review.md`
("OCI worker mode") for the contract and the C1 redaction
parity delta.

## queue / queue show [<owner/repo#n>] [--json]

Bare `caduceus queue` is an alias for `queue show` with no issue (list form).
List every queue entry as a table (key, phase, ticket type, attempts,
generation, age) or print full detail for one entry, including its finalization
checkpoint (branch, run id, stage, PR). Read-only: `show` snapshots under the
shared state lock, never writes, and does not take the daemon lock, so it is
safe to run alongside a live tick. `--json` emits the `queue/1.0` envelope; a
missing entry yields a `"no_entry"` diagnostic and a non-zero exit.

## queue reset <owner/repo#n> [--dry-run] [--json] [--force-finalization-reset]

Return a `Failed`, `Skipped`, or `NeedsAttention` entry to `Queued`, clearing
the retry counter and run-tracking fields. The saved finalization checkpoint is
preserved by default so a follow-up tick resumes from the saved branch / PR;
`--force-finalization-reset` drops it after warning about the affected branch
and pull request — the remote branch and PR are never deleted by the daemon. The
live path takes the daemon lock and refuses to run while an active claim file
exists for the entry. `--dry-run` prints the planned change without mutating
anything.

## queue reprocess <owner/repo#n> [--dry-run] [--json]

Create a new generation for an issue: the generation counter is incremented and
a terminal entry moves back to `Queued` with the retry counter cleared and no
backoff, making it immediately claimable on the next tick. Use it to fast-track
a retry after fixing the root cause, or to reopen a finished entry. Refuses only
`AwaitingReview` (human review must complete first). Distinct from `reset`,
which retries the same generation. The live path mutates state under the queue's
exclusive lock but does not take the daemon lock; prefer running it while no
tick is in flight. `--dry-run` prints the current and would-be generation.
`--json` emits the versioned `queue/1.0` envelope used by
`reset`/`remove`/`show`, with an `action: "reprocess"` payload carrying `key`,
`dry_run`, `previous_generation`, and `new_generation` (the generation the store
persisted).

## queue remove <owner/repo#n> [--dry-run] [--force] [--json]

Drop a queue entry entirely. Only the queue entry is removed: the worktree,
claim file, remote branch, and pull request are left for the reaper /
`worktree-gc` and are never touched under any flag. By default it refuses
`InProgress`, `AwaitingReview`, and `Done` entries; `--force` relaxes the phase
guard only — an entry with a live claim file is always refused. If the trigger
label is still on the issue, the next poll re-enqueues a fresh entry; that is
documented behaviour, not a bug (remove the label first to keep the issue out of
the queue). The live path takes the daemon lock; `--dry-run` mirrors the same
guards read-only.

## review / review list [<owner/repo>] [--json]

Bare `caduceus review` is an alias for `review list`. List every review queue
entry as a table (key, phase, attempts, generation, verdict, publication,
run id) with aggregate phase counts (queued, in_progress, done, failed,
skipped, needs_attention) in the header — the former `review status` surface.
An optional `owner/repo` filter scopes both the rows and the counts (same
case-insensitive match the old `status` filter used). Read-only: the daemon
lock is never taken and state is never written. `--json` emits the
`review/1.2` envelope with `counts` and the full per-row field set — repo, PR,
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
`review/1.2` envelope with the reset outcome (`key`, `previous_phase`,
`review_generation`) under the uniform mutation wrapper described below.

## review reprocess <owner/repo> <pr> [--dry-run] [--json]

Create a new generation for a terminal review (`Failed`, `Skipped`,
`NeedsAttention`, or `Done`): bump `review_generation`, re-arm publication
atomically (`Pending`, attempts 0, clear `next_publish_at` /
`last_publish_error`), and move the entry to `Queued`. Refuses `Queued` /
`InProgress` and an active claim file. Like `queue reprocess`, the live path
uses the review exclusive lock but does not take the daemon lock. `--json`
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
tracking how the command was invoked. The `queue` commands still emit their
older mixed `queue/1.0` shapes (bare outcomes for live `queue reset` and for
both `queue remove` modes); that divergence is intentional for now —
unifying the queue envelope is a separate schema revision.

Review CLI field semantics and sticky-comment behaviour are covered in
[docs/auto-review.md](auto-review.md); module map in
[docs/architecture/auto-review.md](architecture/auto-review.md).

## migrate-state --from <path> [--dry-run]

Import a legacy v0 JSON state file into the current schema under
`<state_dir>/state.json`. The import is idempotent (already-present entries are
skipped), takes the daemon lock, validates every record, and leaves live state
unchanged on malformed input. A successful write creates a timestamped backup in
the state directory.

## migrate-state --to-sqlite [--dry-run]

Migrate the JSON issue queue, `state_meta.json`, and Auto Review sidecars
(`review_queue.json`, `review_state.json`, `review_history.json`,
`review_ci_rejections.json`) into the SQLite state store and flip
`state_backend` to `sqlite` in the operator's config. JSON files are preserved
alongside the SQLite store; rollback is config-side. Review tables that already
contain rows are skipped so a later re-run cannot overwrite newer SQLite data
from leftover JSON backups. `review-claims/` stays on disk for both backends.

`--from` and `--to-sqlite` are mutually exclusive;
`--rebuild-incremental-vacuum` and `--full-vacuum` conflict with both
(and with each other). Exactly one migrate-state mode is required.

## migrate-state --rebuild-incremental-vacuum [--dry-run]

Retrofit `auto_vacuum=INCREMENTAL` onto an existing SQLite store via a
verified `VACUUM INTO` rebuild: every user table's row count and a
`quick_check` are compared before and after the swap, the prior
database is preserved as `state.db.backup-<ts>.pre-vacuum` (the backup
class retention never prunes), and a failed install — including the
post-install verification — restores it. Afterwards the tick's
incremental vacuum (step 3.5i) returns pages freed by retention
deletions to the operating system instead of leaving them on the
freelist. Refuses to run while a tick holds either the scheduler
leadership lock or `daemon.lock`. `--dry-run` reports the current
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

Generate minimal non-secret configuration. Requires `$HERMES_HOME` (the command
errors without it). `--dry-run` prints the planned action without writing. This
is the binary's config generator only — the plugin install flow (binary build,
bridge seeding, state directories) is `hermes caduceus setup`.

## The `hermes caduceus` wrapper

The Hermes plugin exposes eleven subcommands. `run`, `review`, `queue`,
`worktree-gc`, and `migrate-state` forward every trailing token verbatim to the
binary — clap is the single source of truth for their flags. A CI drift guard
(`tests/plugin/cli_parity_test.py`) parses the binary's `Command` enum from
`src/cli/mod.rs` and fails when the wrapper set diverges, so a new binary
subcommand breaks CI instead of operators.

```text
hermes caduceus setup [--dry-run]
hermes caduceus doctor [--verbose] [--json]
hermes caduceus status [--json]
hermes caduceus logs [--follow] [--tail N] [--run RUN_ID] [--doctor] [--json]
hermes caduceus run [flags...]
hermes caduceus review <action> [flags...]
hermes caduceus queue <action> [flags...]
hermes caduceus worktree-gc [flags...]
hermes caduceus migrate-state [flags...]
hermes caduceus cron-install [--dry-run] [--verbose]
hermes caduceus cron-remove [--verbose]
```

`hermes caduceus run` blocks for the whole tick: worker supervision alone
defaults to a one-hour timeout, so the wrapper allows up to two hours before
killing the passthrough. For longer-running ticks, run the binary directly (or
via the cron pulse wrapper).

Note the two different doctors: the wrapper's `hermes caduceus doctor` checks
plugin health (binary present, bridge seeded, cron job installed) **and** chains
the binary's own machine contracts — `caduceus doctor --json --skip-canary` for
the live OCI-readiness verdict and `caduceus status --json` for tick freshness —
into one report. Both are read-only inputs. Trusted-host boxes report OCI
readiness as WARN (their OCI checks did not run); a last tick older than 5
minutes is WARN and older than 30 minutes is FAIL (the cron job fires every 2
minutes). WARN is advisory and never changes the exit code, which stays 0/1/2.
`--json` prints one document instead of the report — `command`, `severity` (the
exit code the run returns: 0 `ok`, 1 `config-runtime`, 2
`host-capability-unavailable`), `severity_label`, and a `checks` array of
`{name, status, category, detail, next_action, internal_detail}`. The human
report and the exit codes are unchanged by the flag, and `--verbose` adds
nothing in JSON mode (all fields are always present). The wrapper doctor renders
color and status glyphs on an interactive TTY; piped or CI output stays plain
`[OK]`/`[WARN]`/`[FAIL]` lines with no ANSI bytes. `cron-install`,
`cron-remove`, and `logs` exist only in the wrapper. `hermes caduceus logs`
reads the files the daemon already writes: the live `processor.log` (default:
the last 50 lines; `--follow` streams new lines and reopens the live path when
size rotation renames it, `--tail N` overrides the count, `0` prints the whole
live file). Follow tracks the newest live file only: lines rotated out between
polls can be skipped, and truncation-style rotation is not detected (the daemon
rotates by rename). Rotated history stays in the sibling files
`processor.log.1`, `processor.log.2`, and so on, and is not included in the seed
tail. Also `runs/<run_id>.log` (`--run <run_id>`), and the stored
readiness report (`--doctor`, pretty-printed). A missing state dir or target
prints a diagnostic and exits 1; secrets in log bodies are redacted and `--json`
emits a machine-readable envelope.
