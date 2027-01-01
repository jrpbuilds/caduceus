# Auto Review

Caduceus 3.0 is a standalone, pull-only PR review daemon. Each tick polls watched repositories for
open pull requests, runs new head revisions through a multi-lane LLM finder and blinded verifier,
and publishes an idempotent sticky PR comment plus an advisory `caduceus-review` Check Run.

- Full key and default tables: [configuration.md](configuration.md)
- Daemon/service operations: [operations.md](operations.md)
- State repair and stuck-review recovery: [recovery.md](recovery.md)
- CLI flags and exit codes: [cli.md](cli.md)
- Module map and tick order: [architecture/auto-review.md](architecture/auto-review.md)

## What Auto Review does

- Polls open PRs in `watched_repos` (or repos discovered via GitHub App / token auth when empty).
- Freezes each unseen head revision as an immutable review unit: `owner/repo + PR + head SHA`.
- Computes merge-base (three-dot) diffs over the bare mirror (`in_process` default, or read-only
  mirror mount in `oci`; opt-in forks run from a throwaway quarantine clone).
- Runs three parallel finder lanes (`core/correctness`, `core/security`, `core/performance`),
  deduplicates candidates, and re-judges them with a blinded verifier to produce a structured
  `PASS` or `FAIL` verdict with `Blocking`, `Warning`, or `Suggestion` findings.
- Publishes one sticky comment per PR (`<!-- caduceus-auto-review -->`) and, under GitHub App auth
  on non-fork PRs, an advisory `caduceus-review` Check Run.
- Re-reviews new head SHAs automatically and re-reviews the current head on demand when a trusted
  author comments `/caduceus review`.

What it does **not** do: no inline diff comments, no auto-merge, no coalescing of intermediate
revisions (every admitted SHA is reviewed), and no webhook listener. Review dispatch is controlled
strictly by presence of the `review:` block; the `autoreview` GitHub label is reserved and inert.

## Enabling Auto Review

Auto Review defaults to `review.engine: in_process`, which runs directly inside the daemon tick
over the bare mirror and requires **no `sandbox:` block**. LLM provider settings for `in_process`
are strictly environment variables — a YAML `llm:` block is rejected at load.

### Default engine (`in_process`)

```yaml
# ~/.config/caduceus/config.yaml (flat 3.0 YAML — no caduceus: wrapper)
watched_repos:
  - owner/repo
review:
  instruction: "Focus on correctness, tests, and security."
```

Export the gateway variables in the daemon environment (for example `/etc/caduceus/environment`):

```bash
CADUCEUS_LLM_BASE_URL=https://api.example.com/v1   # any OpenAI-compatible gateway base
CADUCEUS_LLM_MODEL=<finder-model-id>               # fast tool-calling model
CADUCEUS_LLM_MODEL_VERIFIER=<verifier-model-id>    # optional; defaults to CADUCEUS_LLM_MODEL
CADUCEUS_LLM_API_KEY=<gateway-api-key>
```

Any OpenAI-compatible chat-completions endpoint works (direct OpenAI, Anthropic, or Gemini
compatible endpoints, or gateways such as LiteLLM or OpenRouter). Pairing a fast tool-calling
finder model with a distinct, stronger verifier model is recommended. Verify configuration and
gateway capabilities with:

```bash
caduceus doctor --config-check
caduceus doctor --llm-probe
```

Public gateway hosts must use `https://`; `http://` is permitted only for loopback and private/LAN
hosts (see the host matrix in [cli.md](cli.md#doctor)). Model names are trimmed and validated at
load (no interior whitespace/control characters, max 256 characters).

### Containerized engine (`review.engine: oci`)

Opt into container execution with `review.engine: oci`. A `sandbox:` section with a digest-pinned
`sandbox.image` (`name@sha256:<64-hex>`) is required only when `review.engine: oci` is selected
(or when no `review:` block is present at all).

```yaml
watched_repos:
  - owner/repo
sandbox:
  engine: docker                                   # docker | podman
  image: ghcr.io/jrpbuilds/caduceus-worker@sha256:f2bf8aa303bfff31701d46f934fe2de7a3be95649aed1edbc9dd6fb3b0db3e05
  network: unrestricted                            # isolated bridge for LLM egress (never host)
  base_url: https://api.example.com/v1
  model: <finder-model-id>
  verifier_model: <verifier-model-id>              # optional; falls back to sandbox.model
  pass_env:
    - CADUCEUS_WORKER_LLM_API_KEY
review:
  engine: oci
```

Run `caduceus doctor` to confirm OCI readiness before enabling `review.engine: oci`. Full
`sandbox:` and `review:` key tables live in [configuration.md](configuration.md).

### OCI worker mode

In `oci` mode the daemon runs `caduceus worker-run` inside the container. The host writes a JSON
input envelope (`CADUCEUS_INPUT_PATH`: prep bundle, forbidden strings, instruction, budgets,
merge-base/head SHAs, resolved model names, dispatch `run_id`) and mounts the bare mirror read-only
at `CADUCEUS_REPO_PATH`. The worker reads `CADUCEUS_SANDBOX_MODEL`, `CADUCEUS_SANDBOX_BASE_URL`,
optional `CADUCEUS_SANDBOX_VERIFIER_MODEL`, and `CADUCEUS_WORKER_LLM_API_KEY`, runs the same review
engine, and writes the output envelope (`run_id` and `head_sha` echoed) to `CADUCEUS_RESULT_PATH`.
Missing env vars, invalid envelopes, or env/envelope model mismatches fail loudly. GitHub
credentials, daemon config, and the state database never enter the container.

- **Key resolution and residual risk:** when `CADUCEUS_WORKER_LLM_API_KEY` is listed in
  `sandbox.pass_env`, a set `CADUCEUS_WORKER_LLM_API_KEY` wins; if unset or empty, the resolver
  copies the daemon's `CADUCEUS_LLM_API_KEY` into the mode-`0600` container env file (deleted after
  container create; never placed in argv). Load refuses only when both are unset or empty. Using
  one shared key means a compromised worker can spend the host key's budget and share its quota;
  set a dedicated `CADUCEUS_WORKER_LLM_API_KEY` with separate spend limits when isolation matters.
- **Redaction parity delta:** `in_process` scrubs the exact configured LLM key from tool results
  before sending them to the model. Inside `worker-run`, the daemon's redaction secret is not
  injected (`secret: None`), so exact-value tool-result redaction does not run in-container;
  credential-pattern masking still runs in-container and findings scrubbing runs host-side at
  intake. Run the container under its own user/profile rather than sharing a host UID.
- **Digest-pin trust model:** `sandbox.image` requires an immutable `@sha256:` digest, verified
  against the pulled image's repository digest and host architecture before execution. No
  cosign/Sigstore signature check exists, so obtain digests out-of-band (for example from release
  notes) and update or roll back by changing the pin. Container isolation proofs are documented in
  [certification/oci-certification.md](certification/oci-certification.md).

## Discovery, CI gate, and re-reviews

### Eligibility and skip events

A PR is admitted only when it is open, non-draft (unless `review.draft_pull_requests: true`), has
an unseen head SHA, is not a fork (unless the base repo is listed in
`review.fork_policy.allow_fork_prs` — see [fork-trust-posture.md](security/fork-trust-posture.md)),
and passes the CI gate. Ineligible PRs emit structured skip events:

| Condition | Event |
|---|---|
| Draft PR | `review_skipped_draft` |
| Fork PR not in `allow_fork_prs` | `review_skipped_fork_unsupported` |
| Already-reviewed or queued SHA | `review_skipped_already_complete` |
| Known-red CI on base repo | `review_skipped_ci_failed` |
| Closed or merged PR | Never admitted |

### CI gate (`require_ci_pass`)

With `review.require_ci_pass: true` (default), discovery checks combined commit status and check
runs on the **watched base repo**:

- **Known-red CI:** recorded as a durable CI rejection and skipped (`review_skipped_ci_failed`).
  Optional check failures also count as failures.
- **Auto-readmission on rerun:** later polls re-check recorded CI rejections after a failure-only
  backoff (5 / 15 / 30 / 60 minutes). Once the same head SHA's CI is no longer failing, the
  rejection is cleared and the SHA is admitted — no new commit or `/caduceus review` is needed.
- **Pending or absent CI:** admitted immediately so fast-merged PRs are not missed. Fork CI that
  exists only on the fork repo appears absent on the base repo and admits immediately.
- **Ambiguous CI payloads:** unrecognized states or incomplete rollups defer fail-closed and
  re-evaluate on the next poll without recording a failure.

Set `review.require_ci_pass: false` to admit known-red heads too.

### Concurrency and admission budget

Three top-level knobs bound review throughput (all review-only):

- `max_reviews_per_tick` (default `worker_parallelism × 4`, `0` = unbounded) caps per-tick intake.
- `worker_parallelism` (default `1`) caps concurrent review workers across all watched repos.
- `per_repo_parallelism` (default `1`, must be `> 0`) caps concurrent distinct PR/revision reviews
  for one repo within a tick process. Effective same-repo concurrency is
  `min(global permits available, per_repo_parallelism)`. Raise both to parallelize one repo;
  contended same-repo work requeues with retry backoff.

Per-revision leases prevent the identical `(repo, pr, head_sha)` from running twice concurrently.
Different revisions of the same PR may overlap; if an older revision finishes after a newer head
was admitted, the monotonic generation guard suppresses stale publication.

### Explicit re-review (`/caduceus review`)

An allowlisted author can trigger a fresh review of the PR's current head SHA by commenting
`/caduceus review` (configurable via `review.rerun_command`, must start with `/`) on its own line
outside fenced code blocks (```` ``` ```` or `~~~`). Matching is case-insensitive and
whitespace-tolerant.

- Only logins in `feedback_author_allowlist` can trigger; an empty allowlist is fail-closed
  (`review_rerun_skipped_untrusted`). Bot comments are always ignored (`review_rerun_skipped_bot`),
  even if listed.
- Each trigger comment fires once and appends a new generation for the current head SHA.
- While a review is `InProgress`, a new trigger skips (`review_rerun_skipped_in_progress`) rather
  than aborting the active run and fires once the active review completes.

### Cancel on merge (`cancel_if_merged`)

With `review.cancel_if_merged: true` (default), a PR that merges after admission is cancelled at
pre-dispatch (`review_skipped_pr_gone`), in flight via a run-scoped watcher polling every
`review.merge_poll_interval_seconds` (default `30`, emitting `review_cancelled_pr_merged`), or at
finalize (`review_skipped_pr_merged`, setting `last_publish_error: merged` while keeping the queue
phase `Done`). Set `review.cancel_if_merged: false` to publish even if the PR merges mid-run.

## Finder-loop budgets and USD ceilings

### Buckets, presets, and tool batching

Each finder lane selects a budget bucket by diff size (reviewable files and churn; both must hold):

| Bucket | Files | Churn | Rounds | Calls | Tool bytes | Token wall | Diet keys |
|---|---|---|---|---|---|---|---|
| B0 micro | ≤5 | ≤250 | 40 | 160 | 2 MiB | 2,200,000 | 5 |
| B1 standard | ≤15 | ≤1,500 | 56 | 224 | 3 MiB | 3,100,000 | 8 |
| B2 large | ≤60 | ≤6,000 | 72 | 288 | 4 MiB | 4,000,000 | 10 |
| B3 heavy | above B2 | above B2 | 96 | 384 | 4 MiB | 5,300,000 | 12 |

- **Presets (`review.budget_preset`):** `recommended` (default) uses the table above and a default
  `review.token_ceiling` of `6,000,000`. `frugal` scales rounds by `0.6` (floored at 30) with calls
  and token walls scaled by the same effective ratio (tool bytes unchanged) and lowers the default
  `token_ceiling` to `3,000,000`. `expert` keeps recommended walls and honours per-field overrides
  in `review.limits` (`rounds`, `calls`, `tokens`, `tool_bytes`, all `> 0`; rejected without
  `budget_preset: expert`). An explicit `token_ceiling` always overrides the preset default.
- **Ceiling and exhaustion behaviour:** `token_ceiling` is enforced at stage launch points. If
  cumulative spend reaches it, verifier and synth stages are skipped and the review publishes
  partial coverage rather than hard-failing. A lane that hits any loop wall runs one forced-final
  pass over gathered evidence; that single forced-final pass is intentionally outside the loop
  token/USD ceiling (so cumulative spend may overshoot by at most one forced-final call per
  exhausted lane, still bounded by the wall-clock deadline and per-request `max_tokens`).
  Production stage requests set output-token caps (`16,384` for finder/verifier, `4,096` for
  synthesis). Responses that omit usage are bounded per lane and verifier stage under active
  ceilings with a disclosure so blind gateways cannot bypass token or USD ceilings.
- **Prep inclusion cap (`review.max_changed_files`, default `300`, range `1..=1000`):** bounds
  non-deleted files included in prep (deleted files are slot-free; raw diff listing stays capped at
  `1000`). Clean scope needs every diff in turn 1 or a tool read; unseen files mark partial.
- **Tool batching (`review.tool_batching`, default `false`):** routes multi-tool finder replies
  through the batched execution path (ordering, dedupe, freeze accounting) in `in_process` and
  `oci` (`caduceus worker-run`); shipped batch width is 1 (execution stays semantically serial).

### USD ceiling and rate sourcing

`review.usd_ceiling` caps estimated per-review spend in dollars (tracked internally as integer
micro-USD) using **undiscounted standard manufacturer list rates** so ceilings mean the same thing
across gateways and discount tiers. Judging precedence: (1) upstream-reported undiscounted cost,
(2) complete canonical token legs at standard rates, (3) partial legs at standard rates, (4) totals
fallback, (5) no usable usage (judged `$0` and surfaced as a missing-coverage note whenever a
ceiling is set).

When `review.usd_ceiling` is set, every configured finder and verifier model must resolve a rate
card at load (else load refuses naming the unpriced model). Per-model resolution order:

1. Explicit `review.usd_rates` entry in `config.yaml` (always wins).
2. Fresh gateway `/models` fetch cached in `<state_dir>/pricing-cache.json` (mode `0600`, ≤24h).
3. Keyless [models.dev](https://models.dev) registry cache in
   `<state_dir>/registry-pricing-cache.json` (mode `0600`, ≤7d) for proxies/direct endpoints whose
   `/models` omits pricing.
4. Stale gateway pricing cache.
5. Unresolved (refused at load when `usd_ceiling` is set; shown in `caduceus doctor`).

Most standard model IDs resolve automatically without writing `usd_rates`. Declare `usd_rates` when
using custom proxy aliases (for example LiteLLM deployment names), pinning a `long_context` tier,
or overriding list rates. Rates are non-negative decimal `$/Mtok` strings (`input`, `output`, and
`cache_read` required when `usd_ceiling` is set; `cache_write` defaults to `input`, `reasoning`
defaults to `output`; `"0"` declares a free model):

```bash
CADUCEUS_LLM_BASE_URL=http://litellm-proxy:4000/v1
CADUCEUS_LLM_MODEL=review-finder
CADUCEUS_LLM_MODEL_VERIFIER=review-verifier
CADUCEUS_LLM_API_KEY=<proxy-api-key>
```

```yaml
review:
  usd_ceiling: 2.50
  usd_rates:
    review-finder:
      input: "0.50"
      cache_read: "0.05"
      output: "2.00"
    review-verifier:
      input: "1.00"
      cache_read: "0.10"
      cache_write: "1.25"
      output: "5.00"
      long_context:
        threshold_tokens: 200000
        input: "2.00"
        output: "10.00"
```

## Sticky comment and Check Run anatomy

### Execution status vs verdict

Execution status and verdict are distinct fields in state and CLI output ([cli.md](cli.md)):

- **Execution status (`Success` / `Failure`):** did the review pipeline complete? Drives retries.
- **Verdict (`Pass` / `Fail`):** code review outcome (`Fail` iff at least one `Blocking` finding).
  A `Fail` verdict is a `Success` execution.

### Sticky comment layout

The canonical v3 sticky comment (hard-capped at 65,536 bytes with a truncation notice if exceeded)
contains:

1. Hidden marker `<!-- caduceus-auto-review gen=N -->` and, on generation `≥ 2` in `update` or
   `update_notify_on_change` mode, a `> [!IMPORTANT]` updated-commit banner.
2. Verdict heading (`## ✅ Auto review: PASS`, `## ⚠️ Auto review: PASS (partial coverage)`,
   `## ⏭️ Auto review: SKIPPED`, or `## ❌ Auto review: FAIL`) with severity counts, linked short
   SHA, stopped lanes only when a lane stopped, stale-head notice, and degraded alert as needed.
3. Summary, severity-ordered findings table (`Blocking`, `Warning`, `Suggestion`), and collapsible
   `<details>` blocks with category, confidence, explanation, and remediation.
4. Optional collapsed section for findings below `review.min_display_confidence` (default `40` —
   Medium and above; set `70` for High only; display-only with no verdict effect).
5. **Spend footer (opt-in):** rendered **only when `review.show_spend: true`** (default `false`).
   Emits `### 💰 Spend & tokens` with per-stage model/token/cached/tool-call/USD rows, a compact
   cost line (`Cost $X.XX / $Y.YY` when `usd_ceiling` is set, or `Cost $X.XX` when spend was
   recorded without a ceiling), and a pooled `Input ... · Output ... · Cached ...` line. When
   `show_spend` is `false`, token, tool-call, and USD figures remain in logs and capture only.
6. Provenance line (`Engine <version> · N tool calls`), always rendered. The `· ⏱ <duration>` tail
   is omitted when either start or finish stamp is absent or the span is negative.

### Publication modes (`review.publication_mode`)

| Mode | Re-review behaviour | Banner | History |
|---|---|---|---|
| `update` (default) | PATCHes the sticky comment in place | Gen ≥ 2 | One comment |
| `new_comment` | Posts a new comment per generation | None | All kept |
| `update_notify_on_change` | PATCHes sticky; posts notify on first/flip | Gen ≥ 2 | Flips kept |

### Advisory Check Run (`caduceus-review`)

Enabled by default (`review.checks_enabled: true`) with GitHub App auth on non-fork PRs
([github-app-setup.md](github-app-setup.md)); PATs/forks post sticky only. Summary includes
coverage, verdict scope, and incomplete-review notes; `output.text` is omitted. `show_spend`
embeds spend. Partial/Degraded titles add a non-zero count ([configuration.md](configuration.md)).

| Review outcome | Check Run conclusion |
|---|---|
| Clean pass or suggestions only (0 blocking, 0 warnings) | `success` |
| Any blocking finding or execution error | `failure` |
| Pass with warnings, partial, degraded, skipped, or superseded | `neutral` |

## Quick troubleshooting

Use `caduceus review` and `caduceus review show <owner/repo> <pr>` to inspect live queue phases,
verdicts, and `last_publish_error`. See [operations.md](operations.md) for daemon runbooks and
[recovery.md](recovery.md) for state/queue repair (`reset`, `reprocess`, `remove`).

| Symptom | First check |
|---|---|
| No reviews appearing | Check `review:` block, PR eligibility, and `doctor --config-check` / `--llm-probe`. |
| Red-CI PR skipped | Expected (`review_skipped_ci_failed`); reruns auto-admit after backoff. |
| CI check `401` / `403` | Token lacks Checks or Commit-status read permission. |
| Oversized PR skipped | Escaped diff exceeds 1 MiB (`review_skipped_oversized_pr`); deterministic, no retry. |
| Stuck (`NeedsAttention`) | Run `review show`; `review_mutation_violation` is terminal and not retryable. |
| Publication failed | `FailedRetryable` (`last_publish_error`); resumes idempotently without re-running LLM. |
| `last_publish_error: merged` | Normal `cancel_if_merged` quiet skip; queue phase stays `Done`. |
| Repo `404` circuit open | `pr_surface_disabled` or `repo_unreadable` after `circuit_failure_threshold` (3). |
| GitHub App auth error | Run `doctor --skip-canary` (`diagnostic github_app`); see [github-app-setup.md](github-app-setup.md). |
