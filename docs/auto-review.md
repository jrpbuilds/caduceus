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
  # tool_batching: false    # default — omit; true enables concurrent batched tool execution (execution-only); not yet effective on the OCI worker path
  # checks_enabled: true    # default — omit; false disables the advisory Check Run (sticky comment unaffected)
  # token_ceiling: 6000000  # default (3000000 under budget_preset: frugal) — omit for the best experience; launch-point ceiling on tokens per review; an explicit value always wins over the preset default
  # budget_preset: recommended  # recommended (default) | frugal | expert — scales the finder loop's bucket walls; frugal is geometry-preserving (rounds max(0.6×bucket, 30), tokens/calls scaled by the same ratio)
  # limits:  # expert only — per-field loop budget overrides; a limits block without budget_preset: expert is rejected at load
  #   rounds: 96        # each present field replaces that bucket wall; absent fields keep the recommended wall; every value must be > 0
  #   calls: 384
  #   tool_bytes: 4194304
  #   tokens: 5300000
  # usd_ceiling: 2.50  # dollars per review — omit (default) for no USD ceiling; integer micro-USD accounting internally
  # usd_rates:  # standard undiscounted manufacturer rates, required while usd_ceiling is set (see "USD ceiling and standard rates")
  #   deepseek-flash-latest:
  #     input: "0.30"        # $/Mtok decimal strings, non-negative, at most 9 fractional digits
  #     cache_read: "0.006"
  #     cache_write: "0.30"
  #     output: "1.20"
```

Before enabling, run `caduceus doctor` to confirm OCI readiness.

### Finder loop budgets by bucket

Each finder lane runs under the bucket its diff size selects
(reviewable files / churn, both bounds must hold):

| Bucket | Files | Churn | Rounds | Calls | Tool bytes | Token wall | Diet keys |
|---|---|---|---|---|---|---|---|
| B0 micro | ≤5 | ≤250 | 40 | 160 | 2 MiB | 2,200,000 | 5 |
| B1 standard | ≤15 | ≤1,500 | 56 | 224 | 3 MiB | 3,100,000 | 8 |
| B2 large | ≤60 | ≤6,000 | 72 | 288 | 4 MiB | 4,000,000 | 10 |
| B3 heavy | above B2 | above B2 | 96 | 384 | 4 MiB | 5,300,000 | 12 |

Token walls are sized as `rounds × measured tok/round p95 +
final-pass p95 (~32k)`, rounded to the nearest 100k (rate:
54,472 tok/round from the Dec 2026 v8 capture refresh), so
the rounds budget stays reachable at the measured burn
rate within a lane; multi-lane reviews share the 6M token
ceiling, which can bind in aggregate before the summed
lane walls when several lanes burn hot at once. Lanes
burning faster than p95 meet the token wall first. A lane that exhausts any budget finishes through a
single forced-final pass over what it has already found;
candidates emitted before a lane dies are salvaged into
the published outcome flagged lane-unavailable (provisional,
gate-off). The `frugal` preset scales rounds/calls/tokens
by the same effective ratio (rounds ×0.6, floored at 30);
`expert` limits replace individual fields. B2/B3 walls are
provisional — derived from the pooled rate, with no
bucket-stratified captures yet — and are revisited at
≥20-lane refreshes.

### OCI worker mode (`worker-run`)

Under `executor_mode: oci`, the review engine runs inside the
sandbox container as `caduceus worker-run` (OCI slice 2/5).
The binary reads a host-written input envelope
(`CADUCEUS_INPUT_PATH`: prep bundle, voice forbidden-strings,
instruction, budgets as seconds/`max_tokens`, merge-base/head
SHAs, resolved model strings, dispatch `run_id`), builds its
LLM config from the stanza env vars (`CADUCEUS_SANDBOX_MODEL`,
`CADUCEUS_SANDBOX_BASE_URL`, optional
`CADUCEUS_SANDBOX_VERIFIER_MODEL`) plus the dedicated worker
key `CADUCEUS_WORKER_LLM_API_KEY`, runs the same engine over
the read-only mirror checkout at `CADUCEUS_REPO_PATH`, and
writes the output envelope (`schema_version`, `run_id` +
`head_sha` echo, result, capture) to `CADUCEUS_RESULT_PATH`.

Every missing required env var (paths, model, base URL,
worker key), every missing envelope field, and every
env/envelope model disagreement fails the run loudly
(non-zero exit, stderr naming the variable or field). The
only silent fallback is the optional verifier-model var,
which resolves to the model when unset or blank. The
GitHub credential, state database, and daemon config never
enter the container.

One key is enough. The worker slot resolves from the daemon
process environment (for example a systemd
`EnvironmentFile`) via the same-name `sandbox.pass_env` leg
(`pass_env: ["CADUCEUS_WORKER_LLM_API_KEY"]`): when
`CADUCEUS_WORKER_LLM_API_KEY` is set there, that dedicated
value wins; when it is unset (or empty), the resolver copies
the daemon's host `CADUCEUS_LLM_API_KEY` value into the
worker slot instead. The copy travels the unchanged env-file
delivery — under the worker name only, in the mode-`0600` env
file (run dir mode `0700`) that is deleted after container
create; no key value ever appears in argv. Load refuses only
when `pass_env` names the worker key and BOTH daemon values
are unset or empty. The refusal reads `sandbox.pass_env
CADUCEUS_WORKER_LLM_API_KEY requires
CADUCEUS_WORKER_LLM_API_KEY or CADUCEUS_LLM_API_KEY to be set
in the daemon environment`. Equal worker/host values load
normally (the former distinct-key refusal is removed), as do
a distinct dedicated worker key and configs without the
worker key in `pass_env`.

Residual risk, stated plainly: with one shared key the
container holds the host credential, so anything running in
the worker that exfiltrates the environment can spend the
host key's budget, and worker spend is attributed to that
same key (no separate worker budget or quota). Set a
distinct dedicated `CADUCEUS_WORKER_LLM_API_KEY` with its own
spend/quota limits when that isolation matters; it is
honoured whenever present.

Redaction parity delta (C1, omit-and-disclose): in-process,
tool results are scrubbed of the configured LLM key before
they reach the model. In OCI mode the daemon's redaction
secret is not registered inside the worker (the worker
engine runs with `secret: None` under C1), so exact-value
redaction does not apply inside the worker even when the
worker slot carries the host key value; the secret-independent
credential-pattern layer does run in-container and masks
credential-shaped values in both modes (#775). Findings-side
scrubbing still runs host-side at result intake/persist.
Treat anything the finder reads in OCI mode as model-visible
unless it matches a known credential shape.

Env vars are visible to same-uid processes via
`/proc/<pid>/environ`; give the container its own user/profile
rather than sharing the host account (see
`docs/architecture/caduceus-3.md`).

**Image trust model: the digest pin is the trust anchor.** The
`sandbox.image` reference must be pinned by digest
(`name@sha256:<64-hex>`); a reference without `@sha256:` is refused
at config load, so a mutable tag alone can never select the worker
image. When the image is acquired, the daemon verifies that the
image carries a repository digest matching your pin (and that its
architecture matches the host) and fails readiness on a mismatch —
the acquired image is never run unverified. That digest equality
check is the *entire* trust model: **no signature verification
exists** (no cosign/Sigstore or equivalent), so a pin guarantees
you run exactly the content that digest names, and nothing about
who produced it. The trust decision therefore happens when you
choose the digest: source it out-of-band from a channel you trust
independently of the pull itself (for example the publisher's
release notes or a signed checksum listing), and update the pin
deliberately in config when you intend to move — never pin a
digest you only saw in the registry listing you are about to pull
from. Rollback is re-pinning the previous digest. The pull policy
(`sandbox.pull_policy`, default `if_missing`) only controls when
the registry is contacted; every path still verifies against the
pin.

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
- Bot-authored comments never trigger a re-review, even if the bot
  login is on the allowlist: a bot trigger is ignored and recorded
  as `review_rerun_skipped_bot` (S3.4b rerun-trust exclusion).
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
needs no sandbox section. Which `http://` hosts are permitted for
that base URL is the B10 host matrix in `docs/cli.md` (doctor
section). An unknown value fails the config load. A present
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

`auto_review.publication_mode` (`update` (default) | `new_comment` |
`update_notify_on_change`) selects the re-review publication policy:

| Mode | Re-review behaviour | Banner | History |
|---|---|---|---|
| `update` (default) | PATCHes the single sticky comment in place | shown | one comment ever |
| `new_comment` | publishes a fresh comment per review generation | suppressed | every generation preserved |
| `update_notify_on_change` | PATCHes the sticky like `update`, plus one fresh notify comment on first publication and whenever the verdict changes | shown | sticky current; verdict-flip moments preserved as notify comments |

`update` keeps one sticky comment per PR, PATCHed on each re-review.
`new_comment` publishes a fresh comment per review generation and never edits
history — the full comment trail per re-review is kept.
`update_notify_on_change` uses the `update` sticky machinery (banner
included) and additionally posts one fresh comment — the full review body
under a notify marker (`<!-- caduceus-auto-review-notify gen=N -->`) — only
when the verdict differs from the previous generation's (first publication
always notifies), so subscribers are woken exactly when the answer changes
and same-verdict re-reviews stay silent edits. Markers are
generation-tagged (`<!-- caduceus-auto-review gen=N -->`); untagged legacy
comments parse as generation 0. Crash-heal and gone-state marker adoption stay
exactly-once per generation in both lanes (byte-identical re-publication
neither PATCHes nor re-notifies); marker search follows the comment list to
its end without a page cap (exact-generation lookups search from the last
page), so long-lived PRs cannot wedge publication. Switching modes is a
config-only change in either direction: previously published comments are
left untouched and the hybrid adopts the latest-generation comment as its
sticky. An unknown value fails the config load.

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
| `auto_review.show_spend` | `bool` | `false` | `AutoReviewConfig` | Publish the Spend & tokens footer on review comments and in the advisory Check Run summary (byte-identical from one shared renderer); default off keeps token/USD figures in logs and capture (the engine/tool-call provenance line always renders on the sticky) |
| `auto_review.tool_batching` | `bool` | `false` | `AutoReviewConfig` | Execute independent tool calls in one finder reply concurrently (execution-only; prompts, schemas, and budgets unchanged). Default off is the serial path; rollback is flipping this off. Note: the flag does not yet take effect on the OCI worker path — enabling is gated separately |
| `auto_review.checks_enabled` | `bool` | `true` | `AutoReviewConfig` | Publish the advisory `caduceus-review` Check Run alongside the sticky comment (App auth only; fork PRs excluded until the fork-create readout). Default on including an absent block; `false` is sticky-only and downgrade-safe. Independent of `publication_mode` |
| `auto_review.min_display_confidence` | `u64` percent (`0..=100`) | `40` | `AutoReviewConfig` | Display-only collapse: persisted findings below this confidence percent render inside one collapsed section at the end of the sticky (count + threshold percent in the heading; each finding still expandable with its exact confidence %). The default `40` (Medium and above) collapses nothing among gate-decided findings (the gate drops those below 40); rare gate-exempt rows below 40 collapse too, with count and expand retained. Raise to `70` for High only. No effect on gating, verdict, ranking, or persistence |
| `auto_review.merge_poll_interval_seconds` | `u64` | `30` | `:254` | In-flight merge-watcher poll interval; must be `> 0` |
| `auto_review.budget_preset` | enum | `recommended` | `BudgetPreset` | Per-review budget posture: `recommended` (default) is behaviour-identical to the pre-preset config; `frugal` scales the finder loop's bucket walls geometry-preserving (rounds `max(0.6×bucket, 30)`, tokens/calls by the same effective ratio, tool bytes unchanged) and defaults `token_ceiling` to `3000000`; `expert` keeps the recommended walls and honours `auto_review.limits`. Any other value is a hard config error at load |
| `auto_review.limits` | block | absent (no overrides) | `ExpertLimits` | Expert per-field loop-budget overrides (`rounds`/`calls`/`tool_bytes`: `usize`, `tokens`: `u64`); each present field replaces that bucket wall, absent fields keep the recommended wall. Present without `budget_preset: expert` is rejected at load; every value must be `> 0` |
| `auto_review.token_ceiling` | `u64` | `6000000` (`3000000` under `budget_preset: frugal`) | `DEFAULT_TOKEN_CEILING` / `DEFAULT_TOKEN_CEILING_FRUGAL` | Per-review token ceiling, enforced at stage launch points; an explicit value always wins over the preset default. We recommend leaving this at the default for the best experience: the default is set high so reviews complete properly on projects of any size, and the ceiling only binds on a review whose lanes fail to converge. Enforcement: each finder lane's token wall is capped at this value, and once cumulative spend reaches it the verifier and synth stages are skipped rather than started; the published review then reports the ceiling and its partial coverage. A review never hard-fails mid-run because of this limit. Note the finder lanes run concurrently, so finder-stage spend can overshoot the ceiling before the cumulative check fires — lower it to bound worst-case per-review cost (at the extreme, e.g. `100000`, most reviews publish partial coverage); raise it if your reviews legitimately need more room (the per-review wall-clock limit still applies). Must be `> 0`; `0` is rejected at load |
| `auto_review.usd_ceiling` | decimal dollars | absent (no USD ceiling) | `:329` (`RawAutoReviewConfig`) | Per-review USD ceiling in dollars (e.g. `2.50`); converted to integer micro-USD at load. Must be finite and `> 0`. Setting it requires a resolvable rate for both the finder and verifier models — a config `usd_rates` entry or a gateway-fetched card (see "USD ceiling and standard rates" / "Automatic rates sourcing") |
| `auto_review.usd_rates` | map of rate blocks | absent | `:336, :346` (`UsdRates`) | Standard undiscounted per-model rates in nano-USD per million tokens, keyed by the resolved model name (or LiteLLM proxy alias). Required for every leg declared here while `usd_ceiling` is set (undeclared models may resolve from the gateway pricing cache instead); `input`/`output` always required, `cache_read` required while the ceiling is set, `cache_write` defaults to the `input` rate and `reasoning` to the `output` rate when absent; optional `long_context` tier. Rates are parsed from plain non-negative decimal $/Mtok strings (≤9 fractional digits); zero is legal and declares a free model. See "USD ceiling and standard rates" |
| `lab` | block | absent | `LabConfig` | Verification-lab profiles; absent = no repo is lab-eligible. Independent of `sandbox` and `auto_review.fork_policy` |
| `lab.fork_policy.allow_fork_prs` | `list[string]` | `[]` | `LabForkPolicy` | Watched **base** repo slugs opted into lab runs for fork PRs; empty/absent = fail-closed. Enabling fork *review* does not enable lab |
| `lab.profiles` | map of blocks | absent | `LabProfile` | Keyed by watched repo slug (`owner/repo`); a key not in `watched_repos` is a load error |
| `lab.profiles.<repo>.image` | string | required | `LabProfile` | Digest-only reference `name@sha256:<64 hex>`; tag-only forms are load errors |
| `lab.profiles.<repo>.pull_policy` | enum | `if_missing` | `OciPullPolicy` | `never` / `if_missing` / `always` |
| `lab.profiles.<repo>.setup_commands` | `list[list[string]]` | `[]` | `LabProfile` | Literal argv arrays from daemon YAML only; may be empty |
| `lab.profiles.<repo>.test_command` | `list[string]` | required | `LabProfile` | Literal argv array; must be non-empty |
| `lab.profiles.<repo>.network.setup` | enum | `none` | `SandboxNetwork` | The only phase that may have network egress (`unrestricted`) |
| `lab.profiles.<repo>.network.test` | enum | `none` | `SandboxNetwork` | Must be `none`; anything else is a load error |
| `lab.profiles.<repo>.ceilings.setup_wall_seconds` | `u64` | required | `LabCeilings` | Per-phase wall; absent or `0` refuses load (no default) |
| `lab.profiles.<repo>.ceilings.test_wall_seconds` | `u64` | required | `LabCeilings` | Per-phase wall; absent or `0` refuses load (no default) |
| `lab.profiles.<repo>.ceilings.repro_wall_seconds` | `u64` | required | `LabCeilings` | Per-phase wall; absent or `0` refuses load (no default) |
| `lab.profiles.<repo>.resources.cpus` | `f64` | `2.0` | `LabResources` | Lab-only resources; never read from `sandbox.resources`; must be finite and `>= 0.25` |
| `lab.profiles.<repo>.resources.memory_mb` | `u64` | `2048` | `LabResources` | Must be `>= 64` |
| `lab.profiles.<repo>.resources.pids` | `u64` | `256` | `LabResources` | Must be `>= 16` |
| `lab.profiles.<repo>.resources.tmpfs_mb` | `u64` | `256` | `LabResources` | Must be `>= 1` |
| `lab.profiles.<repo>.resources.shm_mb` | `u64` | `64` | `LabResources` | Must be `>= 1` |
| `lab.profiles.<repo>.effort` | enum | required | `LabEffort` | `none` / `low` / `medium` / `high`; absent or unknown is a load error (no default) |
| `max_reviews_per_tick` | `u32` | `worker_parallelism × 4` | `:378` | Top-level; `0` = unbounded |
| `worker_parallelism` | `u32` | `1` | `:415` | Top-level global pool permits (all repos, issues + reviews) |
| `per_repo_parallelism` | `u32` | `1` | `:433` | Top-level per-repo cap **per tick process** (overlapping ticks multiply it host-wide); effective same-repo concurrency per process = `min(global permits available, per_repo_parallelism)`; must be `> 0` |
| `state_backend` | `String` | `"json"` | `:319` | `"json"` or `"sqlite"`; review supports both |
| `executor_mode` | `ExecutorKind` | `TrustedHost` | `:425` | Auto Review requires `oci` |
| `sandbox` | block | absent | `:136, :437` | Required when `executor_mode: oci` |
| `github_app` | block | absent | `GitHubAppConfig` | GitHub App installation-token auth. When present it takes precedence over the static token chain (`$CADUCEUS_GITHUB_TOKEN` → `$GITHUB_TOKEN` → `gh auth token`); a PEM load failure is a hard error with **no fallback** to a user PAT. The final `gh auth token` rung is deprecated: resolving through it logs a deprecation warning (Phase 3 slice S3.2a) — migrate to App config or `CADUCEUS_GITHUB_TOKEN`. A config still carrying a `github_token` value fails to load (rung deleted in Phase 3 slice S3.2b) — move the token to `CADUCEUS_GITHUB_TOKEN`. See "GitHub App authentication" under Troubleshooting |
| `github_app.app_id` | `u64` | required | | GitHub App ID; must be `> 0` |
| `github_app.private_key_path` / `github_app.private_key_env` | string | exactly one required | | PEM source: a `.pem` path on disk, or the name of the env var holding the PEM. Both set (or neither) is a load error. The env name must not be worker-visible: a name matched by `worker_env_allowlist` or a default worker allowlist entry is rejected at load (the conventional `CADUCEUS_GITHUB_APP_PRIVATE_KEY` is hard-denied from workers like every credential name) |
| `github_app.installation_id` | `u64` | absent | | Installation pin (`> 0` when set): every repo uses this installation. Absent = resolve the installation per repo owner via the API (cached per owner) |

### Lab profiles

The top-level `lab:` block declares per-repo verification-lab profiles.
Commands (`setup_commands` / `test_command`) exist only as literal argv
arrays in daemon YAML: no key can name a repo file or script path, unknown
keys are load errors, and an argv[0] with a `./` or `../` prefix is refused
at load — the operator-written daemon config is the only command source.
Each phase ceiling under `ceilings:` is required and must be `> 0`; there
are no defaults, so a profile cannot load until the operator supplies the
walls. Lab fork eligibility is its own deny-by-default policy
(`lab.fork_policy.allow_fork_prs`, naming watched base repos) and is
independent of `auto_review.fork_policy.allow_fork_prs`: opting a repo into
fork review does not opt it into lab. Resources are a separate per-profile
`resources:` block, never read from `sandbox.resources` or review budgets,
and the test phase never gets network egress (`network.test` must be
`none`). A watched repo with no profile is not lab-eligible.

Dispatch (Track L, L3) is two-phase by construction: setup commands
run first under `network.setup` (the only phase that may fetch),
then the test command runs offline with the network forced to
`none`, in fresh detached lab worktrees at the head SHA (and at the
merge-base for an optional repro). Each phase is bounded by its
ceiling wall — a phase that overruns is killed and recorded, and a
failed setup short-circuits the test instead of producing a partial
success. Repro compares the base and head test outcomes:
identical outcomes are concordant, differing terminal outcomes are
divergent (both output digests are recorded), and anything
non-terminal (timeout, cancellation, setup failure) is
`inconclusive`, never forced. Lab dispatch is not yet wired into
claim processing; results persist via the LabResult envelope in a
later slice.

### USD ceiling and standard rates

`auto_review.usd_ceiling` caps estimated per-review spend at a dollar budget
alongside the token ceiling. Spend is **judged at standard manufacturer list
rates** — the undiscounted rates you declare in `auto_review.usd_rates` — so
the ceiling means the same thing regardless of which provider or gateway
routed the request: discounts, negotiated pricing, free tiers and BYOK fee
pass-through never move the judged figure. Upstream-reported charges are kept
as telemetry only.

Judging precedence, highest first:

1. an upstream-reported undiscounted inference cost, when the provider
   reports one;
2. the canonical token legs (uncached input, cache read/write, visible
   output, reasoning) priced at your declared standard rates;
3. a partial-legs estimate (observed legs priced at the same rates; the
   unobserved legs are not invented);
4. a totals-only fallback (reported prompt/completion totals, or total
   tokens at the higher of the input/output rates);
5. no usable usage at all: judged $0 and counted as missing coverage — the
   published review carries a `USD ceiling: N response(s) reported no usable
   usage (judged $0, missing coverage)` note whenever a ceiling is set, so
   blind spend is never silent.

Rate format: each `usd_rates` entry is keyed by the exact model name the
review resolves (the LiteLLM proxy alias when routed through a proxy — see
below) and holds decimal $/Mtok strings. `input` and `output` are always
required; `cache_read` is required while `usd_ceiling` is set; `cache_write`
defaults to the `input` rate and `reasoning` to the `output` rate. An optional
`long_context` block (`threshold_tokens` required and `> 0`; any unset
long-context leg defaults to the base card's rate for that leg) prices
requests whose billable input
reaches the threshold at the long-context tier. A rate of `"0"` is legal and
declares a free model. Setting `usd_ceiling` without a resolvable rate for
both the finder model (`llm.model`) and the verifier model
(`llm.verifier_model`, falling back to the finder model) — from
`usd_rates` below, the gateway pricing cache, or the models.dev
registry — is a load error naming the unpriced model.

#### Automatic rates sourcing (gateway fetch)

When a USD ceiling is set, the daemon also sources standard rates from
the gateway itself: at loop start it GETs the OpenAI-compatible
models catalog (`{base}/v1/models`, or `{base}/models` when the base
already ends in `/v1`) when the cache is missing or older than 24h
(lazily, on the first tick that finds it stale; throttled after
failures), with the same Bearer key as chat completions, and
persists the returned per-model nano-USD cards to
`<state_dir>/pricing-cache.json` (0600). If a stage model still
does not resolve at load (no override, no cache card), load
makes one startup fetch attempt before refusing, so a model
swap needs no hand-written rates; per-tick refreshes are also
applied to the running daemon's in-memory rates, not just
persisted for the next restart. Resolution per model, at
config load:

1. your `usd_rates` entry (always wins, untouched);
2. a fresh gateway fetch (cache age ≤ 24h);
3. the models.dev registry (fetch age ≤ 7d; older is treated as
   absent) — the fallback for routes whose `/models` carries no
   pricing (LiteLLM proxy, direct OpenAI-compatible providers);
4. a stale gateway cache (still binds — yesterday's list price beats
   no price);
5. unresolved.

Gateway prices are the lead-route **list** prices: plan discounts bill
less than judged, which is conservative for ceiling enforcement.
Caduceus uses published list prices as-is; subscription billing
differences are not modelled. A `null` or missing required
pricing leg (`input`, `cached_input`, `output`) means *unknown* —
that entry is skipped, never treated as free; the only free is an
explicit gateway `0` (the `:free` promo spelling). `cache_write`
is the one exception: `null`/missing retains the entry with the
leg unset, priced as `input`. The catalog carries no
reasoning/long-context legs; the defaults above absorb that
(`reasoning` := `output`, `cache_write` := `input`), and a config
override entry replaces the whole card when you need to pin a
`long_context` tier. With `usd_ceiling` set and a stage model
unresolvable from every source, load refuses naming the model; with
the ceiling unset the daemon loads with a loud warning and the footer
simply omits USD. `caduceus doctor` shows the per-model outcome
(`override` / `fetched (<age> ago)` / `registry (<age> ago)` /
`stale (<age> ago)` / `unresolved` / `not configured`) in its USD
pricing rows.

When the gateway itself prices nothing (LiteLLM proxy, direct
providers), Caduceus falls back to the public
[models.dev](https://models.dev) catalog: a keyless GET of
`https://models.dev/api.json`, persisted to
`<state_dir>/registry-pricing-cache.json` (0600, schema-versioned),
refreshed at load/tick when older than 7d. Registry ids resolve by
exact key or `canonical_model_id`, then vendor-scoped
(`vendor/model`), then the explicit deployment-alias table, then
bare id only when every provider carrying that id lists the same
price — conflicting prices are ambiguous and count as unresolved,
never guessed. A trailing `:free` tag resolves the base entry at
its list price. A LiteLLM deployment **alias** that is not itself
a registry model id resolves only when listed in the explicit
alias table (currently `deepseek-flash-latest` →
`deepseek-v4-flash`; an alias whose target is absent falls
through to unresolved): with a ceiling set, load refuses naming
an unlisted alias (declare it in `usd_rates` — the explicit
door — or name the underlying model); doctor shows the row as
`unresolved`. Registry prices are vendor
list prices in USD per million tokens, converted to the same
nano-USD cards; an all-zero registry entry is the only priced-free
registry card.

Time-varying pricing (peak/off-peak multipliers): declare the single
**standard (base/off-peak) list rate** per model. Judging always uses that
one rate, so a peak-hour review is judged at the base rate even if the wallet
was charged double — the ceiling bounds standard-rate spend, not wallet spend.

Required-fields summary per provider row (Tier 1 and Tier 2; the token-leg
fields the client extracts — your rate entry must cover every leg the row
can report):

| Provider row | Legs reported | Rate entry must declare |
|---|---|---|
| Experiential (OpenAI-wire) | input (split uncached/cache-read/cache-write), output (visible + reasoning), `cost` charged witness | `input`, `output`, `cache_read` while ceiling set; `cache_write`/`reasoning` optional (default to `input`/`output`) |
| OpenRouter (OpenAI-wire) | input/output totals (no cache detail in the standard shape), `cost`, `cost_details.upstream_inference_*` witnesses, `is_byok` | `input`, `output`, `cache_read` while ceiling set (priced at $0 for unreported cache legs) |
| LiteLLM proxy (standard OpenAI-wire shape) | same standard shape as the underlying route; `response_cost` is charged telemetry only | automatic: models.dev registry fallback (underlying model id or `vendor/model`); key the entry by the proxy **alias** with the underlying model's standard rates when you declare `usd_rates` override |
| DeepSeek direct (OpenAI-compat base `https://api.deepseek.com`) | input split miss/cache-read via `prompt_tokens_details.cached_tokens` (duplicated top-level as `prompt_cache_hit_tokens`/`prompt_cache_miss_tokens`), output incl. `reasoning_tokens` when present; no cache-write leg (implicit caching), no cost field — judged **Computed** when the reported legs reconcile against the total (cached detail present; the unreported write leg pins at zero by the identity), **Estimated** when they do not, at the declared card either way | `input` (cache-miss), `output`, `cache_read` (cache-hit) while ceiling set; key by the exact configured model id (`deepseek-flash`, `deepseek-v4-pro`) |
| Z.ai direct (GLM, base `https://api.z.ai/api/paas/v4`) | trio plus optional `prompt_tokens_details.cached_tokens` (implicit context reuse); no reasoning count (thinking rides content), no cache-write leg, no cost field — judged **Computed** with cached detail present (reported legs reconcile; omitted legs pin at zero), **Estimated** without it (the prompt prices at the input rate, superset estimate) | `input`, `output`, `cache_read` (cached input) while ceiling set, declared even though reporting is intermittent; key by the exact configured model id (`glm-5.4`, `glm-5.3-flash`) |
| Mistral direct (La Plateforme OpenAI-compat base `https://api.mistral.ai/openai/v1`, public preview) | trio plus `prompt_tokens_details.cached_tokens` when the compat base returns native detail (prompt incl. cached, 64-token blocks); `audio_tokens`/`service_tier` ignored; no reasoning count, no cache-write leg — judged **Computed** when detail is present and the reported legs reconcile, **Estimated** on the compat bare-trio shape (input-rate superset) | `input`, `output`, `cache_read` while ceiling set (10%-of-input standard where the model row shows no cached price); key by the exact configured model id (`mistral-large-latest`, …) and declare the card for your configured endpoint variant (Standard/Batch/Priority, regional) |
| xAI direct (Grok, base `https://api.x.ai/v1`) | OpenAI names: prompt incl. `prompt_tokens_details.cached_tokens`, reasoning reported in `completion_tokens_details` either inside completion (subset) or outside it (disjoint — core reconciliation against `total_tokens` picks the reading that reconciles); no cache-write leg, no judged cost field (`usage.cost_in_usd_ticks` is billed-after-discount telemetry core does not read) — judged **Computed** when the reported legs reconcile against the total under either reading, **Estimated** when they do not, at the declared card either way | `input`, `output`, `cache_read` while ceiling set; key by the exact configured model id (`grok-4.20`, `grok-4.7`); declare the `long_context` tier (threshold 200000 on current models, 2× legs) where applicable; `reasoning` defaults to `output` |
| OpenAI direct (Chat Completions, base `https://api.openai.com/v1`) | richest Tier-2 shape: `prompt_tokens_details{cached_tokens, cache_write_tokens}` (cache-write TTL sub-detail ignored), `completion_tokens_details{reasoning_tokens}` inside completion (predicted-output rejects ride inside completion and price at output); no cost field; response `service_tier` ignored — judged **Computed** when the reported legs reconcile against the total (all legs report, or omitted legs pin at zero by the identity), Estimated when a route omits detail subfields without reconciling | `input`, `output`, `cache_read` while ceiling set; declare `cache_write` at the one TTL standard your traffic writes — 30m vs 12h are not sub-priced in core (prep §7.2); declare the `long_context` tier (threshold 272000 incl. cached on current models, all-tokens repricing) per configured tier card (Standard/Fast/Batch differ); key by the exact configured model id |

LiteLLM routing example — point Caduceus at the proxy and key rates by alias:

```yaml
# in the LiteLLM proxy config:
model_list:
  - model_name: caduceus-finder
    litellm_params:
      model: anthropic/claude-haiku-4-5
      api_key: ...
  - model_name: caduceus-verifier
    litellm_params:
      model: openai/gpt-5-mini
      api_key: ...
```

```yaml
llm:
  base_url: http://litellm-proxy:4000/v1
  model: caduceus-finder
  verifier_model: caduceus-verifier
auto_review:
  enabled: true
  usd_ceiling: 2.50
  usd_rates:
    caduceus-finder:        # replace with the underlying model's verified standard rates (values above are illustrative)
      input: "1.00"
      cache_read: "0.10"
      cache_write: "1.25"
      output: "5.00"
    caduceus-verifier:
      input: "0.25"
      cache_read: "0.025"
      output: "2.00"
```

DeepSeek direct example — the LLM surface is env-only (a YAML `llm:` block
is rejected at load), so point Caduceus at the OpenAI-format base via
environment and declare the published **off-peak** standard card in the
`auto_review` config fragment (peak hours, Mon–Fri 01:00–04:00 and
06:00–10:00 UTC, bill at 2× in the wallet but are judged at the base card
per the single-standard rule above):

```bash
CADUCEUS_LLM_BASE_URL=https://api.deepseek.com
CADUCEUS_LLM_MODEL=deepseek-flash
CADUCEUS_LLM_MODEL_VERIFIER=deepseek-v4-pro
CADUCEUS_LLM_API_KEY=...  # your DeepSeek API key
```

```yaml
# config fragment (see the config docs for the mandatory
# executor_mode/sandbox blocks that accompany auto_review):
auto_review:
  enabled: true
  usd_ceiling: 2.50
  usd_rates:
    deepseek-flash:
      input: "0.15"        # cache-miss input
      cache_read: "0.003"  # cache-hit input
      output: "0.60"
    deepseek-v4-pro:
      input: "0.66"
      cache_read: "0.022"
      output: "1.98"
```

DeepSeek reports no cache-write quantity (implicit caching), so responses
judge **Computed** when the reported legs reconcile against the total — the
unreported write leg pins at zero by the identity — and **Estimated** only
when they do not; declare the
card above as-is (no `cache_write` entry needed — it would price a leg
DeepSeek never reports).

Z.ai direct example — same env-only LLM surface (see the DeepSeek example
above), GLM ids keyed verbatim. Cached-input **storage** fees stay excluded
from the judged card (currently "Limited-time Free" on Z.ai's published
pricing):

```bash
CADUCEUS_LLM_BASE_URL=https://api.z.ai/api/paas/v4
CADUCEUS_LLM_MODEL=glm-5.3-flash
CADUCEUS_LLM_MODEL_VERIFIER=glm-5.4
CADUCEUS_LLM_API_KEY=...  # your Z.ai API key
```

```yaml
# config fragment (see the config docs for the mandatory
# executor_mode/sandbox blocks that accompany auto_review):
auto_review:
  enabled: true
  usd_ceiling: 2.50
  usd_rates:
    glm-5.3-flash:
      input: "0.15"
      cache_read: "0.03"   # cached input
      output: "0.50"
    glm-5.4:
      input: "1.40"
      cache_read: "0.26"
      output: "4.40"
```

Mistral direct example — same env-only LLM surface (see the DeepSeek
example above), pinned to the OpenAI-compatible preview base. The
response `service_tier` is ignored for judging: declare the standard card
for the endpoint variant you configured (Standard, Batch, Priority, or a
regional endpoint) under your configured model id. Because the compat
base is a public preview, re-capture the usage fixtures if Mistral
changes its shape:

```bash
CADUCEUS_LLM_BASE_URL=https://api.mistral.ai/openai/v1
CADUCEUS_LLM_MODEL=mistral-large-latest
CADUCEUS_LLM_MODEL_VERIFIER=mistral-large-latest
CADUCEUS_LLM_API_KEY=...  # your Mistral API key
```

```yaml
# config fragment (see the config docs for the mandatory
# executor_mode/sandbox blocks that accompany auto_review):
auto_review:
  enabled: true
  usd_ceiling: 2.50
  usd_rates:
    mistral-large-latest:   # re-verify against La Plateforme before relying on these
      input: "0.50"
      cache_read: "0.05"    # 10%-of-input cached standard
      output: "1.50"
```

xAI direct example — same env-only LLM surface (see the DeepSeek example
above). The long-context tier (≥200000 billable input tokens on current
models, priced 2×) rides the optional `long_context` block; server-side
tool fees are outside token judging:

```bash
CADUCEUS_LLM_BASE_URL=https://api.x.ai/v1
CADUCEUS_LLM_MODEL=grok-4.20
CADUCEUS_LLM_MODEL_VERIFIER=grok-4.7
CADUCEUS_LLM_API_KEY=...  # your xAI API key
```

```yaml
# config fragment (see the config docs for the mandatory
# executor_mode/sandbox blocks that accompany auto_review):
auto_review:
  enabled: true
  usd_ceiling: 2.50
  usd_rates:
    grok-4.20:
      input: "1.25"
      cache_read: "0.20"
      output: "2.50"
      long_context:
        threshold_tokens: 200000
        input: "2.50"
        cache_read: "0.40"
        output: "5.00"
        reasoning: "5.00"
    grok-4.7:
      input: "2.00"
      cache_read: "0.50"
      output: "6.00"
      long_context:
        threshold_tokens: 200000
        input: "4.00"
        cache_read: "1.00"
        output: "12.00"
        reasoning: "12.00"
```

OpenAI direct example — same env-only LLM surface (see the DeepSeek
example above). Declare the card for the service tier you configure
(Standard below; Fast and Batch/Flex publish different cards, and the
response `service_tier` is ignored for judging). `cache_write` is the
single blended rate for the TTL your traffic writes (30m values shown;
12h writes publish at 2× the 30m rate). Long tier applies to every leg
once billable input (including cached) reaches 272000 tokens, so declare
`reasoning` inside `long_context` too — an unset long-context leg falls
back to the base card, not the long rate:

```bash
CADUCEUS_LLM_BASE_URL=https://api.openai.com/v1
CADUCEUS_LLM_MODEL=gpt-6.2-sol
CADUCEUS_LLM_MODEL_VERIFIER=gpt-6.3-astra
CADUCEUS_LLM_API_KEY=...  # your OpenAI API key
```

```yaml
# config fragment (see the config docs for the mandatory
# executor_mode/sandbox blocks that accompany auto_review):
auto_review:
  enabled: true
  usd_ceiling: 2.50
  usd_rates:
    gpt-6.2-sol:
      input: "2.00"
      cache_read: "0.10"
      cache_write: "2.50"   # 30m write standard
      output: "10.00"
      long_context:
        threshold_tokens: 272000
        input: "4.00"
        cache_read: "0.20"
        cache_write: "5.00"
        output: "15.00"
        reasoning: "15.00"
    gpt-6.3-astra:
      input: "8.00"
      cache_read: "0.40"
      cache_write: "10.00"
      output: "40.00"
      long_context:
        threshold_tokens: 272000
        input: "16.00"
        cache_read: "0.80"
        cache_write: "20.00"
        output: "60.00"
        reasoning: "60.00"
```

Maintainer-verified standard rate entries (list prices, undiscounted; refresh
on provider price changes and re-verify before editing):

| Model | input | cache_read | cache_write | output | Provenance |
|---|---|---|---|---|---|
| `deepseek-flash-latest` (Experiential route) | `0.30` | `0.006` | `0.30` | `1.20` | Experiential catalogue, fetched 2026-12-18 |
| `deepseek/deepseek-v4.1-flash-1214` (OpenRouter route) | `0.034` | `0.0135` | — | `0.55` | OpenRouter models API, fetched 2026-12-18 |
| `deepseek-flash` (DeepSeek direct, off-peak standard) | `0.15` | `0.003` | — (implicit caching) | `0.60` | DeepSeek published pricing (api-docs.deepseek.com), fetched 2026-12-18; peak = 2×, judged at base card |
| `deepseek-v4-pro` (DeepSeek direct, off-peak standard) | `0.66` | `0.022` | — (implicit caching) | `1.98` | DeepSeek published pricing (api-docs.deepseek.com), fetched 2026-12-18; peak = 2×, judged at base card |
| `glm-5.4` (Z.ai direct) | `1.40` | `0.26` | — (implicit reuse; storage excluded) | `4.40` | Z.ai published pricing (docs.z.ai), fetched 2026-12-18 |
| `glm-5.3-flash` (Z.ai direct) | `0.15` | `0.03` | — (implicit reuse; storage excluded) | `0.50` | Z.ai published pricing (docs.z.ai), fetched 2026-12-18 |
| `grok-4.20` (xAI direct) | `1.25` | `0.20` | — (implicit caching) | `2.50` | xAI published models & pricing (docs.x.ai), fetched 2026-12-18; long-context (≥200000) 2×: `2.50`/`0.40`/`5.00` |
| `grok-4.7` (xAI direct) | `2.00` | `0.50` | — (implicit caching) | `6.00` | xAI published models & pricing (docs.x.ai), fetched 2026-12-18; long-context (≥200000) 2×: `4.00`/`1.00`/`12.00` |
| `gpt-6.2-sol` (OpenAI direct, Standard) | `2.00` | `0.10` | `2.50` (30m write; 12h publishes at 2×) | `10.00` | OpenAI published pricing (developers.openai.com), fetched 2026-12-18; long (≥272000) `4.00`/`0.20`/`5.00`/`15.00` |
| `gpt-6.3-astra` (OpenAI direct, Standard) | `8.00` | `0.40` | `10.00` (30m write; 12h publishes at 2×) | `40.00` | OpenAI published pricing (developers.openai.com), fetched 2026-12-18; long (≥272000) `16.00`/`0.80`/`20.00`/`60.00` |

Pending verification (not maintainer-verified — do not treat as list
pricing until confirmed): `mistral-large-latest` (Mistral direct,
Standard variant) at input `0.50` / cache_read `0.05` (10%-of-input
cached standard) / cache_write — (implicit prefix caching) / output
`1.50`, from the Mistral docs pricing FAQ worked example ($0.5 in /
$1.5 out; cached input up to 90% off), fetched 2026-12-18. Re-verify the
per-model/variant card on La Plateforme before relying on these numbers;
the example above carries them only as a starting card.

When a ceiling is set, the published sticky comment's footer carries a
USD spend line — pooled judged spend against the ceiling at standard
rates, with the judged-source split named (upstream / computed /
estimated), e.g. `**USD spend:** $1.5 of $2.5 at standard rates
(computed $1.5)`. A ceiling with no judged spend renders `(no judged
spend)`; responses without usable usage still surface through the
missing-coverage note in the Degraded segment. Reviews run without a
ceiling render exactly as before.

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

### GitHub App authentication

With a `github_app` block configured, every GitHub API call and git
fetch authenticates as the App: the daemon mints a short-lived RS256
JWT from the App private key, exchanges it for a per-installation
token (`POST /app/installations/{id}/access_tokens`, cached until five
minutes before expiry), and presents git transport with username
`x-access-token`. Resolution is per repository — the URL's
`/repos/{owner}/{repo}` segment (API) or the mirror's repo identity
(git) selects the installation; an `installation_id` pin routes
everything to one installation. A request that cannot be attributed
to a repo fails closed (no credential) unless an installation is
pinned; it never borrows another repo's token. Under App auth the
transport additionally refuses — with an error, before anything is
sent — any repository request that resolves no installation
credential (unparseable repository, repository owned by no
installation, or a failed mint/resolve/exchange), and any
cross-origin request
(credentials are never sent off-origin, and no unauthenticated
fallback is permitted); a silent anonymous send would surface only
as a rate-limit 403 loop indistinguishable from a GitHub outage.

When `watched_repos` is empty, discovery under App auth lists the
App's installation repositories (`GET /app/installations`, then
`GET /app/installations/{id}/repositories`, JWT-scoped; a pinned
`installation_id` lists only that installation) instead of
`GET /user/repos` — that endpoint is user-scoped and rejects App
credentials, so routing discovery through it under App auth would
send no credential and fail as anonymous rate-limit 403s before any
repo is ever polled. Under a static token, discovery keeps the
`/user/repos` path.

Failure semantics are deliberate: if the PEM cannot be loaded
(missing env var, unreadable key file) or cannot be parsed, client
construction fails fast — load failures name only the source (path
or env var name), parse failures report the parse error itself —
and the daemon never degrades to unauthenticated
calls, which would surface as an anonymous rate-limit 403 loop
indistinguishable from a GitHub outage. (This applies to the
*daemon's* environment: a key readable in an interactive shell —
where `doctor` passes — may still be absent or unreadable to the
service user; the startup error names the exact source to fix.)
A per-request exchange failure at runtime likewise sends no
credential for that call rather than falling back to a user PAT.
`caduceus doctor` surfaces the cause on
its `diagnostic github_app` line (PASS: token minted; FAILURE:
credentials unloadable, key rejected, or exchange failed; SKIP: no
pin and no parseable `watched_repos` entry to probe). The line never
contains token or key material and never changes the readiness
verdict.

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