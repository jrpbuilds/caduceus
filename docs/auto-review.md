# Auto Review

Auto Review is Caduceus's PR review half. The daemon polls watched repositories
for open pull requests, detects new head revisions, and runs each one through an
isolated, read-only OCI worker. The result is a structured PASS/FAIL verdict
published as a single sticky PR comment — one comment per PR, updated in place
as the PR evolves.

Module map and tick placement:
[docs/architecture/auto-review.md](architecture/auto-review.md). Wiki mirror:
[Auto Review](https://github.com/jrpbuilds/caduceus/wiki/Auto-Review).

## What Auto Review does

- Monitors PRs in `watched_repos` through the existing cron tick.
- Treats each previously unseen head revision as an immutable review unit —
  identity is `repository + PR number + head SHA`.
- Runs the review in a detached-HEAD worktree at the exact frozen revision,
  using merge-base (three-dot) diff semantics — the PR's own changes, never the
  base branch's drift.
- Produces a structured verdict: PASS or FAIL, with findings rated Blocking,
  Warning, or Suggestion, each carrying a title, body, optional path/line, and
  remediation guidance.
- Publishes one stable, idempotent sticky comment per PR, updated in place on
  new revisions.
- Re-reviews new revisions automatically; no manual trigger is needed.
- Re-reviews the current head on demand when a trusted author comments
  `/caduceus review` on the PR.

What it does **not** do: no inline review comments, no auto-merge, no
coalescing of intermediate revisions (every admitted SHA is reviewed). It
**does** read GitHub's combined commit status and check-runs APIs to gate
admission when `require_ci_pass` is on (the default).

## Enabling Auto Review

Auto Review requires OCI execution — reviewing untrusted PR content needs
containment. The minimal config looks like this:

```yaml
executor_mode: oci
sandbox:
  image: registry.example.com/caduceus-worker@sha256:<64-hex-digest>
  # ... other sandbox fields as documented in the wiki
auto_review:
  enabled: true
  # require_ci_pass: true   # default — omit; false also admits known-red heads
  # token_ceiling: 6000000  # default (3000000 under budget_preset: frugal) — omit for the best experience; launch-point ceiling on tokens per review; an explicit value always wins over the preset default
  # budget_preset: recommended  # recommended (default) | frugal | expert — scales the finder loop's bucket walls; frugal is geometry-preserving (rounds max(0.6×bucket, 30), tokens/calls scaled by the same ratio)
  # limits:  # expert only — per-field loop budget overrides; a limits block without budget_preset: expert is rejected at load
  #   rounds: 96        # each present field replaces that bucket wall; absent fields keep the recommended wall; every value must be > 0
  #   calls: 384
  #   tool_bytes: 4194304
  #   tokens: 3400000
```

Before enabling, run `caduceus doctor` to confirm OCI readiness.

### TrustedHost is rejected

If `auto_review.enabled` is `true` and `executor_mode` is `trusted_host`, config
load fails with this deliberate error:

```text
auto_review.enabled requires OCI execution: set executor_mode: oci
and provide a valid sandbox: section (digest-pinned image).
TrustedHost offers no containment for reviewing untrusted PR
content. Run `caduceus doctor` or see the configuration docs
```

The fix is both changes named in the message: switch to `executor_mode: oci` and
provide a valid `sandbox:` block with a digest-pinned image.

## How reviews are discovered and run

PR polling is a step inside the existing daemon tick, between issue polling and
the queue drain.

### Eligibility

A PR is admitted for review only when **all** of the following hold:

- The PR is open.
- The PR is not a draft, unless `draft_pull_requests: true` is set.
- The head SHA has not been reviewed before, is not already queued, and is
  not recorded as CI-failed (when `require_ci_pass` is on).
- The PR is not a fork, unless the base repo is listed in
  `auto_review.fork_policy.allow_fork_prs`. Allowed forks are reviewed through a
  per-PR quarantine clone — a throwaway clone that is never a second remote on
  the persistent mirror; see
  [docs/security/fork-trust-posture.md](security/fork-trust-posture.md).
- With `require_ci_pass: true` (the default): a head SHA whose combined
  commit status + check runs on the **watched base repo** are already known
  failing is skipped durably. Pending or absent CI admits immediately —
  waiting for a green observation loses PRs merged inside that window.

When a PR does not qualify, the daemon emits a structured skip event rather than
silently ignoring it:

| Condition | Event |
|---|---|
| Draft PR | `review_skipped_draft` |
| Fork PR (not in `allow_fork_prs`) | `review_skipped_fork_unsupported` |
| Already-reviewed / queued / CI-failed SHA | `review_skipped_already_complete` |
| CI failed (first sight) | `review_skipped_ci_failed` |
| Closed or merged PR | Never admitted |

### CI gate limits (v1)

- Pending CI admits on first sight, so a head whose CI later fails may
  already be reviewed. A PR merged before the first poll after it leaves
  draft still gets no review (closed/merged rows are never admitted), and
  `cancel_if_merged` (default) suppresses a review whose PR merges mid-run.
- Ambiguous CI payloads (unrecognized states/conclusions, envelopes
  claiming unseen checks) defer admission fail-closed and re-evaluate on
  the next poll; they are never recorded as failures.
- A green re-run of a previously failed SHA (same commit) is not auto-admitted;
  use `/caduceus review` or push a new head.
- Optional check failures block (no required-checks-only filter).
- Fork CI that exists only on the head repository looks like no CI and is
  admitted (the gate queries the watched base repo only).
- If a poll lands before GitHub has registered any check, both counts are 0 and
  the SHA is admitted; a later red result does not cancel that run.

### Admission budget

`max_reviews_per_tick` (top-level config, default `worker_parallelism × 4`) caps
how many reviews a single tick will admit. `0` means unbounded. This prevents
one busy repository from flooding the shared worker pool.

### Concurrency: two independent knobs

Two top-level settings bound how much runs at once:

- `worker_parallelism` (default `1`) — the global worker-pool size:
  the maximum number of workers in flight across **all** watched
  repos (issue fixes and reviews share the pool).
- `per_repo_parallelism` (default `1`) — the maximum number of
  concurrent workers for **one** repository **within a single tick
  process**, counting distinct targets (distinct PR revisions, or
  distinct issues). The global semaphore has the same
  per-process scope; the host-wide lease excludes only the
  identical target. Overlapping tick processes sharing one state
  dir therefore each apply their own caps, so host-wide same-repo
  concurrency can reach the cap × the number of overlapping
  processes (in the normal one-daemon deployment there is one).

The effective same-repo concurrency per tick process is
`min(global permits available, per_repo_parallelism)`. Raising
`worker_parallelism` alone widens execution across repositories
but does **not** parallelize a single repo: at the default
`per_repo_parallelism: 1` the one-worker-per-repo bound still
holds — contended same-repo admissions defer via the requeue
path (default backoff 300s) instead of waiting in-tick. For a
single-repo watch, raise both — e.g. `worker_parallelism: 4` with
`per_repo_parallelism: 4` allows up to four same-repo reviews
(distinct PRs/revisions) to overlap. The identical PR revision
is never executed twice concurrently at any setting
(per-revision lease exclusion), so a duplicate admission for a
running revision is requeued rather than run in parallel.
Successive revisions of the same PR are distinct targets and may
overlap; if the older run finishes after the newer head was
admitted, its publish is suppressed by the generation guard —
one wasted worker run, never a stale sticky comment.

`per_repo_parallelism` must be `> 0`; `0` fails config load.

### Revision-triggered re-review

When a PR pushes a new head SHA, the next poll discovers it and admits a new
review. The old review against the old SHA stays valid and finalizable; the new
review is a separate run. The head SHA is frozen at discovery and never
re-resolved.

### Explicit re-review via a trusted comment

An allowlisted author can request a re-review of the current head SHA by
commenting the trigger command on the PR:

```text
/caduceus review
```

- The default command is `/caduceus review`; configure
  `auto_review.rerun_command` to change it. Matching is case-insensitive and
  whitespace-tolerant, but the command must be its own line — `/caduceus review`
  inside a longer sentence does **not** match, and a line inside a fenced code
  block (```` ``` ```` or `~~~`) is ignored.
- Only authors on the top-level `feedback_author_allowlist` can trigger. An
  untrusted author's trigger is ignored and recorded as
  `review_rerun_skipped_untrusted`; with an empty allowlist no trigger is ever
  accepted (fail-closed).
- A trusted trigger enqueues an explicit re-review of the PR's **current** head
  SHA — even if that SHA was already reviewed. Each explicit run appends its own
  history row for the same SHA; no schema change is involved. Each trigger
  comment fires **exactly once**: once a review has been queued for it, the same
  comment is ignored on later polls (`skipped_no_trigger`), so a persistent
  comment cannot re-enqueue the same review every tick. Posting a **new**
  trigger comment starts a new review.
- While a review is already running (`InProgress`), a fresh trigger is skipped
  with `review_rerun_skipped_in_progress` instead of replacing the active run —
  the request fires once the current review finishes. Re-running never abandons
  a running review.
- Polling never does this: automatic discovery still skips already-reviewed SHAs
  with `review_skipped_already_complete`.

### Draft behaviour

By default, draft PRs are skipped with `review_skipped_draft`. Set
`auto_review.draft_pull_requests: true` to admit them.

### Run and attempt semantics

The queue entry owns execution attempts; `ReviewState` has no `attempt_count`
field. Publication retries are separate from worker retries and are tracked on
`ReviewState.publication_attempt_count`.

## The review verdict and sticky comment

### Verdict vs execution status

These are intentionally distinct and must never be conflated in logs or operator
reading:

- **Execution status** (`Success` or `Failure`) — did the review execute? Drives
  retry.
- **Verdict** (`Pass` or `Fail`) — did the code pass? Drives publication only.

A FAIL verdict is a successful execution; a FAILED status is an infrastructure
failure. The CLI separates the two fields for the same reason (see
[docs/cli.md](cli.md)).

### Findings

Each finding carries:

- `severity`: `Blocking`, `Warning`, or `Suggestion`
- `title`, `body`
- Optional `path` (repo-relative, no leading `/`), `line` (1-based, requires a
  path)
- Optional `remediation`

### Sticky comment

One comment per PR, marked with `<!-- caduceus-auto-review -->`. The comment is
updated in place on new revisions; superseded generations are suppressed by a
monotonic publication guard so an older run can never overwrite a newer one.
Re-publishing the same result is byte-identical (idempotency requirement).

Re-reviews (generation 2 and later, `update` mode) prepend a `> [!IMPORTANT]`
banner naming the new reviewed commit and the generation, so the update is
visible without opening the comment's edit history.

`auto_review.engine` (`oci` (default) | `in_process`) selects which engine
executes admitted reviews. `oci` is the shipped sandbox-worker path and is
byte-identical to pre-Phase-1 behaviour. `in_process` (Caduceus 3.0 Phase 1)
runs the static engine inside the daemon tick over the bare mirror — no
worktree, no worker — and publishes native v2 rows labelled "Provisional: no
verifier yet" until the Phase 2 gate lands. It requires `CADUCEUS_LLM_MODEL`
and an explicit `CADUCEUS_LLM_BASE_URL` (no silent provider default) and
needs no sandbox section. An unknown value fails the config load. A present
`CADUCEUS_LLM_MODEL` / `CADUCEUS_LLM_MODEL_VERIFIER` value is shape-checked
at load: interior whitespace or control characters (values are trimmed
first), or a length over 256 characters, fail the load (unset/blank
remains legal at load and is enforced at engine entry).

The recommended finder value, billed to Experiential Labs platform
credits, is `deepseek-flash-latest` (included at $0 on Pro plans;
pinned `deepseek-v4.1-flash-1214` is the runner-up if alias drift is
unacceptable during calibration). This is operator-set env, not a code
default (R04). The verifier value (`claude-haiku-5.5` where configured)
is unchanged.

`auto_review.publication_mode` (`update` (default) | `new_comment`) selects the
re-review publication policy:

| Mode | Re-review behaviour | Banner | History |
|---|---|---|---|
| `update` (default) | PATCHes the single sticky comment in place | shown | one comment ever |
| `new_comment` | publishes a fresh comment per review generation | suppressed | every generation preserved |

`update` keeps one sticky comment per PR, PATCHed on each re-review.
`new_comment` publishes a fresh comment per review generation and never edits
history — the full comment trail per re-review is kept. Markers are
generation-tagged (`<!-- caduceus-auto-review gen=N -->`); untagged legacy
comments parse as generation 0. Crash-heal and gone-state marker adoption stay
exactly-once per generation in both modes; an unknown value fails the config
load.

### Cancel on merge (default on)

Closed or merged PRs are never admitted. When a PR merges **after** admission,
`cancel_if_merged` (default `true`) cancels the review instead of posting a
sticky comment:

1. **Pre-dispatch** — if the PR is already merged when the claim fetches it,
   quiet skip with `review_skipped_pr_gone` reason `merged`.
2. **In-flight** — a run-scoped watcher polls GitHub every
   `merge_poll_interval_seconds` (default `30`) and cancels only that worker's
   child token on merge (`review_cancelled_pr_merged`). Sibling workers and the
   tick are unaffected. Transport or API failures are fail-open (the run stays
   up); the first failure and every tenth consecutive failure after that are
   logged at warn so a permanently dead watcher is visible.
3. **Finalize** — if the worker finished but the PR merged in the poll gap,
   publication is skipped with `review_skipped_pr_merged` and
   `last_publish_error: merged` (no comment HTTP).

Set `auto_review.cancel_if_merged: false` to restore the previous
dispatch-run-and-publish-on-merge behaviour at all three stages.

## Config reference

All keys below are validated at load time; `deny_unknown_fields` is on both the
top-level `Config` and the `AutoReviewConfig` block, so a typo'd key is a load
failure, not a silent ignore.

| Key (YAML) | Type | Default | Source | Notes |
|---|---|---|---|---|
| `auto_review` | block | absent (disabled) | `src/infra/config/mod.rs:216` | Absent means disabled; no downstream code may read it |
| `auto_review.enabled` | `bool` | `false` | `:219` | Explicit opt-in |
| `auto_review.draft_pull_requests` | `bool` | `false` | `:222` | When `false`, drafts skip with `review_skipped_draft` |
| `auto_review.rerun_command` | `string` | `/caduceus review` | `:229` | Trusted-comment re-review trigger; must be non-empty and start with `/` |
| `auto_review.fork_policy.allow_fork_prs` | `list[string]` | `[]` | `:236, :279` | Per-repo opt-in for fork PRs; empty = fail-closed, no fork review |
| `auto_review.require_ci_pass` | `bool` | `true` | `:247` | Hold back heads with known-red CI; `false` admits red heads too |
| `auto_review.cancel_if_merged` | `bool` | `true` | `:251` | Cancel reviews whose PR merges; `false` restores publish-on-merge |
| `auto_review.merge_poll_interval_seconds` | `u64` | `30` | `:254` | In-flight merge-watcher poll interval; must be `> 0` |
| `auto_review.budget_preset` | enum | `recommended` | `BudgetPreset` | Per-review budget posture: `recommended` (default) is behaviour-identical to the pre-preset config; `frugal` scales the finder loop's bucket walls geometry-preserving (rounds `max(0.6×bucket, 30)`, tokens/calls by the same effective ratio, tool bytes unchanged) and defaults `token_ceiling` to `3000000`; `expert` keeps the recommended walls and honours `auto_review.limits`. Any other value is a hard config error at load |
| `auto_review.limits` | block | absent (no overrides) | `ExpertLimits` | Expert per-field loop-budget overrides (`rounds`/`calls`/`tool_bytes`: `usize`, `tokens`: `u64`); each present field replaces that bucket wall, absent fields keep the recommended wall. Present without `budget_preset: expert` is rejected at load; every value must be `> 0` |
| `auto_review.token_ceiling` | `u64` | `6000000` (`3000000` under `budget_preset: frugal`) | `DEFAULT_TOKEN_CEILING` / `DEFAULT_TOKEN_CEILING_FRUGAL` | Per-review token ceiling, enforced at stage launch points; an explicit value always wins over the preset default. We recommend leaving this at the default for the best experience: the default is set high so reviews complete properly on projects of any size, and the ceiling only binds on a review whose lanes fail to converge. Enforcement: each finder lane's token wall is capped at this value, and once cumulative spend reaches it the verifier and synth stages are skipped rather than started; the published review then reports the ceiling and its partial coverage. A review never hard-fails mid-run because of this limit. Note the finder lanes run concurrently, so finder-stage spend can overshoot the ceiling before the cumulative check fires — lower it to bound worst-case per-review cost (at the extreme, e.g. `100000`, most reviews publish partial coverage); raise it if your reviews legitimately need more room (the per-review wall-clock limit still applies). Must be `> 0`; `0` is rejected at load |
| `max_reviews_per_tick` | `u32` | `worker_parallelism × 4` | `:378` | Top-level; `0` = unbounded |
| `worker_parallelism` | `u32` | `1` | `:415` | Top-level global pool permits (all repos, issues + reviews) |
| `per_repo_parallelism` | `u32` | `1` | `:433` | Top-level per-repo cap **per tick process** (overlapping ticks multiply it host-wide); effective same-repo concurrency per process = `min(global permits available, per_repo_parallelism)`; must be `> 0` |
| `state_backend` | `String` | `"json"` | `:319` | `"json"` or `"sqlite"`; review supports both |
| `executor_mode` | `ExecutorKind` | `TrustedHost` | `:425` | Auto Review requires `oci` |
| `sandbox` | block | absent | `:136, :437` | Required when `executor_mode: oci` |

### The `autoreview` label

The `autoreview` GitHub label is **reserved and inert**:

- No daemon code polls it.
- No PR eligibility requires it.
- It must never be applied to issues as a classification label.

Dispatch is flag-based (`auto_review.enabled: true`); the label has no dispatch
effect.

## Observability

Auto Review emits structured event names during discovery, dispatch, execution,
finalization, and migration, pinned by `review_event_catalog_test` and
catalogued in the architecture doc.

Use the review CLI to inspect live state:

```bash
caduceus review                              # list (default)
caduceus review list [<owner/repo>] [--json]
caduceus review show <owner/repo> <pr> [--json]
caduceus review reset <owner/repo> <pr> [--dry-run] [--json]
caduceus review reprocess <owner/repo> <pr> [--dry-run] [--json]
caduceus review remove <owner/repo> <pr> [--dry-run] [--force] [--json]
```

See [docs/cli.md](cli.md) for the full per-row field list and the `review/1.2`
JSON envelope.

## Troubleshooting

### "Auto Review will not start" — TrustedHost rejection

Symptom: `caduceus run` fails at config load with the error quoted in [Enabling
Auto Review](#enabling-auto-review).

Fix: switch to `executor_mode: oci` and add a valid `sandbox:` block with a
digest-pinned image. Run `caduceus doctor` to verify readiness.

### "Reviews are not appearing"

Checklist:

1. Is `auto_review.enabled: true` present in the config?
2. Does `caduceus doctor` report `READY` or `UNAVAILABLE`?
3. Does `caduceus review` / `review list` show queued or in-progress entries?
4. Are PRs open, non-draft (or `draft_pull_requests: true` set), and not forks
   (or listed in `allow_fork_prs`)?
5. With the default CI gate: is the head's CI already known-red (durably
   skipped)? Look for `review_skipped_ci_failed`. A 401/403 in the
   log means the token cannot read Checks / Commit statuses (fine-grained
   tokens need those permissions; classic `repo` already covers both).
6. Check the daemon log for other skip events (`review_skipped_draft`,
   `review_skipped_fork_unsupported`, etc.).

### Stuck review

Run `caduceus review show <owner/repo> <pr>` to see the review state, verdict,
publication state, and last error. A review may be genuinely in progress, or it
may be blocked by:

- A mutation violation (`review_mutation_violation`) — terminal, routes to
  `NeedsAttention`. Retry cannot fix a contract violation.
- An unavailable head SHA (`review_skipped_head_sha_unavailable`) — the PR was
  force-pushed and the old SHA is gone. The next poll discovers the new SHA and
  admits a new review. Not `NeedsAttention`.
- A gone PR (`review_skipped_pr_gone` with reason `pr_not_found`,
  `closed_unmerged`, or `merged`) — permanently moot. Not `NeedsAttention`.
- An in-flight merge cancel (`review_cancelled_pr_merged`) — terminal skip,
  attempts unchanged. Not a requeue.
- A finalize merge skip (`last_publish_error: merged`, event
  `review_skipped_pr_merged`) — the worker finished; only the sticky comment
  was suppressed. Queue phase stays `Done`.

### Failed finalization or publication

If the sticky comment fails to publish, `ReviewState` enters `FailedRetryable`
with `publication_attempt_count`, `next_publish_at`, and `last_publish_error`
persisted. The model is never re-run because publication failed; resume is
idempotent via `sticky_comment_id`. A quiet merge skip also sets
`last_publish_error: merged` but leaves the review `Done` with
`publication_state` published and no comment HTTP.

### Draft PRs are skipped

Set `auto_review.draft_pull_requests: true` to admit them. The default is
`false`.

### Fork PRs are skipped

Fork PRs — and PRs whose head repository cannot be identified — are skipped with
`review_skipped_fork_unsupported` unless the base repo is listed in
`auto_review.fork_policy.allow_fork_prs`. Allowed forks are reviewed through a
per-PR quarantine clone; denied forks keep the fail-closed behaviour. See
[docs/security/fork-trust-posture.md](security/fork-trust-posture.md) for the
trust model before enabling fork review.

### Oversized PR

If the diff alone exceeds the 1 MiB budget, the run is skipped via
`review_skipped_oversized_pr` without consuming the normal worker retry budget.
The event is deterministic: retrying cannot change unreviewable input.

### A watched repo's PR list returns 404

GitHub returns `404` for `GET /repos/{owner}/{repo}/pulls` when the Pull
Requests feature is disabled (even for an admin), and also when the repo is
gone, renamed, or the token lost access. The daemon classifies the first
case with a one-shot `GET /repos/{owner}/{repo}`:

| Structured `reason` | Meaning | Remediation |
| --- | --- | --- |
| `pr_surface_disabled` | Repo GET 200; PR surface off | Enable Pull Requests, or remove the slug from `watched_repos` |
| `repo_unreadable` | Repo GET 404/403 | Fix the slug / token, or remove it from `watched_repos` |

After `circuit_failure_threshold` consecutive conclusive 404s (default 3),
the repo is excluded from PR polling and counted in `repos_circuit_open`
instead of `failed_repos`. Re-probe uses the shared circuit knobs
(`circuit_open_interval_seconds`, default 30 minutes). Enabling the feature
or fixing access clears the row on the next successful list. Transient
failures (5xx, transport, inconclusive probes) never open the circuit.