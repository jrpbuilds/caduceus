# Auto Review architecture

Module map for the shipped review-only path. Operator how-to:
[docs/auto-review.md](../auto-review.md). Fork trust detail:
[docs/security/fork-trust-posture.md](../security/fork-trust-posture.md).

## Product placement

Caduceus 3.0 is a review-only PR daemon: one tick (`caduceus run`, or
`caduceus run --loop` under a supervisor) polls watched repositories for
open pull requests and runs an LLM review — finder plus blinded verifier —
publishing a sticky comment and a `caduceus-review` Check Run. Review is
opt-in via a `review:` config block. The 2.x ticket/`autofix` path and the
issue queue are deleted; the `autoreview` GitHub label is reserved and
inert. `review.engine` selects the engine:

- `in_process` (default): the daemon runs the engine directly over the
  bare mirror, against the gateway configured by `CADUCEUS_LLM_BASE_URL`,
  `CADUCEUS_LLM_MODEL` (optionally `CADUCEUS_LLM_MODEL_VERIFIER`), and
  `CADUCEUS_LLM_API_KEY`. No `sandbox:` block is needed.
- `oci`: the daemon runs `caduceus worker-run` inside a digest-pinned
  worker container under a required `sandbox:` block; the container env
  and envelopes are the whole configuration.

## Engine pass (`src/review/engine/`)

Prep assembles a mirror-derived bundle (diff hunks, file inventory,
static-analysis lane); the prep and static lanes feed three parallel
category-partitioned LLM finder lanes — `core/correctness`,
`core/security`, `core/performance` — each running its own finder loop
over read-only mirror tools; candidate findings dedupe; then a blinded
verifier — a fresh-context model re-reading the cited code — re-judges
each candidate, and the [verifier gate](../configuration.md) (`review.gate_mode`) turns the
verifier half plus gate input into a Pass/Fail verdict. Verdicts derive from persisted rows only;
capture records and sticky comments never mutate a verdict.

## Tick order (review-relevant steps)

From [`src/daemon/tick/mod.rs`](../../src/daemon/tick/mod.rs):

1. Config, lock, state open, cadence / rate gates
2. Reap / GC / retention (claims, worktrees, run artifacts, backups)
3. Discover watched repos; poll open PRs and admit genuinely new head
   revisions (eligibility, mirror fetch + merge-base capture), bounded by
   `max_reviews_per_tick`
4. Scan PR comments for the trusted `rerun_command` (default
   `/caduceus review`); enqueue same-SHA re-reviews
5. Poll due/retryable sticky-comment publications (step 5.6,
   `review_finalize_step`)
6. Claim review entries through the worker pool (JoinSet, bounded by
   `max_reviews_per_tick`), supervise each run, finalize and publish
7. Persist tick outcome

## Module map

| Area | Path | Role |
| --- | --- | --- |
| Config | `src/infra/config/` | `review:` / `sandbox:` blocks, engine + key validation |
| Discovery | `src/daemon/tick/review_discovery/` | PR eligibility, fork gate, admission |
| Re-run | `src/daemon/tick/review_rerun.rs` | Trusted-comment same-SHA re-review |
| Engine | `src/review/engine/` | Prep, lanes, finder, dedupe, blinded verifier, gate, capture |
| LLM | `src/llm/` | Gateway client, capability tiers/probe, USD pricing |
| Orchestration | `src/daemon/orchestration/review_run.rs` | Claim → mirror/worktree → engine → result |
| Executor / OCI | `src/executor/` | `SandboxSpec`, OCI lifecycle, container bridge env |
| Publication | `src/review/sticky_comment/`, `src/github/check_run.rs` | Sticky comment + `caduceus-review` Check Run |
| Fork quarantine | `src/repo/fork_quarantine.rs`, `src/github/fork_gate.rs` | Opt-in fork review without polluting the mirror |
| Worker contract | `src/worker/` | Container env + `ReviewResult` schema, heartbeats |
| GitHub App | `src/github/client/app_provider.rs` | App (JWT → installation token) transport |
| State | `src/state/review/` | Review queue + history (JSON or SQLite) |
| CLI | `src/cli/review/` | `review` / `list\|show\|reset\|reprocess\|remove` |

## Contracts worth remembering

- **Identity of a review unit:** `owner/repo` + PR number + head SHA
  (frozen at admission).
- **Diff semantics:** merge-base (three-dot) against the frozen head.
- **Execution status vs verdict:** infrastructure Success/Failure vs
  Pass/Fail code outcome — never conflate (the CLI separates them).
- **Sticky comment marker:** `<!-- caduceus-auto-review -->` (generation
  tagged when needed). `publication_mode`: `update` | `new_comment` |
  `update_notify_on_change`. Check Runs publish under the fixed name
  `caduceus-review`.
- **Forks:** fail-closed unless the base repo is in
  `review.fork_policy.allow_fork_prs`; allowed forks use a throwaway
  quarantine clone.
- **Merge after admission:** with `cancel_if_merged` (default on), a
  merge is a run-scoped cancel (child `CancellationToken` + publication
  backstop), never a tick-wide cancel. `cancel_if_merged: false` keeps
  dispatch-run-publish.
- **Workers never get GitHub tokens.** The container env exports only the
  pinned `CADUCEUS_*` set, `HOME`/`TMPDIR`, and explicit
  `sandbox.pass_env` entries; `denied_name` blocks GitHub tokens and
  denied credentials, and the daemon env is never inherited.

## Related docs

- Operator guide: [../auto-review.md](../auto-review.md)
- CLI: [../cli.md](../cli.md)
- OCI certification:
  [../certification/oci-certification.md](../certification/oci-certification.md)
- Migration: [../migration.md](../migration.md)
