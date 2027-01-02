# Configuration

Caduceus reads one flat YAML file with no `caduceus:` wrapper (cut in 3.0; fails load).
Unknown keys fail load (`deny_unknown_fields`), so every supported key is listed here.

Resolution order, first wins:

1. `$CADUCEUS_CONFIG` — explicit path; a set-but-missing file is a hard error.
2. `~/.config/caduceus/config.yaml`

Config changes apply next tick (or restart of `run --loop`). `caduceus setup` writes a
non-secret skeleton and never overwrites an existing file — see [install.md](install.md).

## Minimal configuration

```yaml
poll_interval_seconds: 120
watched_repos:
  - example-org/example-repo
review:
  engine: in_process
  instruction: "Focus on correctness, tests, and security."
```

The `review:` block's presence enables PR review. Without it the daemon loads only if a `sandbox:`
section is present (see [Review engine](#review-engine)).

## Core keys

| Key | Default | Meaning |
|---|---|---|
| `watched_repos` | `[]` | `owner/repo` slugs to poll. |
| `poll_interval_seconds` | `120` | Minimum tick cadence. |
| `state_dir` | `~/.local/state/caduceus` | Root of all daemon state. |
| `state_backend` | `json` | `json` or `sqlite`. |
| `run_timeout_seconds` | `3600` | Hard kill for a hung review. |
| `max_attempts_per_review` | `3` | Per-review retry budget. |
| `retry_backoff_seconds` | `300` | Spacing between retries. |
| `dry_run` | `false` | Skip the review pipeline (see below). |
| `worker_parallelism` | `1` | Global concurrent-review cap (`1..=64`). |
| `per_repo_parallelism` | `1` | Same-repo concurrency cap (`1..=64`). |
| `max_reviews_per_tick` | `parallelism × 4` | New heads admitted per tick. |
| `feedback_author_allowlist` | `[]` | Trusted rerun-command authors. |
| `comment_forbidden_strings` | `[]` | Outbound text reject list. |
| `api_base` | `https://api.github.com` | GitHub.com/GHES (`https`; loopback `http://` local). |
| `repo_storage_root` | `<state_dir>/repos` | Mirrors and worktrees (absolute after `~`). |

- An empty `watched_repos` discovers the credentials' repos: GitHub App
  installations first, else `/user/repos`. Explicit `null` on operator-critical
  keys (such as `watched_repos`, allowlists, paths, and `sandbox`) fails load;
  omit a key to use its default.
- `state_dir`, `log_path`, `repo_storage_root`, and `github_app.private_key_path`
  must be absolute after leading-`~` expansion. `state_dir` must not be a symlink.
- `discovery_max_pages` is bounded `1..=1000`; `worker_parallelism` and
  `per_repo_parallelism` are `1..=64`; `api_base` allows loopback `http://`
  (`localhost`, `127.0.0.0/8`, `::1`) without path checks for local mocks.
- `state_backend` selects the store; `caduceus migrate-state --to-sqlite`
  flips it — see [recovery.md](recovery.md).
- `run_timeout_seconds` replaces the 2.x `worker_timeout_seconds`.
- `dry_run` (also `CADUCEUS_DRY_RUN`) skips PR discovery, rerun listening, dispatch, publication;
  the tick still exercises config, auth, repo discovery. `max_reviews_per_tick: 0` means unbounded.
- `feedback_author_allowlist` — exact GitHub `user.login` strings (not numeric IDs) whose
  comment matching `review.rerun_command` triggers re-review of the current head; bot comments
  are rejected before the allowlist check, even allowlisted bots. Empty or padded entries fail
  load; matching stays exact.
- `comment_forbidden_strings` — outbound comment text with any configured substring is rejected.
- `repo_storage_root` is created mode `0700`; a symlink is refused.

Reference keys (defaults): `log_path` `<state_dir>/processor.log`,
`log_max_bytes` 10 MiB, `log_keep_files` 5, `http_timeout_seconds` 60,
`git_timeout_seconds` 300, `transcript_max_bytes` 10 MiB,
`run_retention_days` 30, `review_history_retention_days` 90,
`run_artifact_bytes_ceiling` 512 MiB, `capture_bytes_ceiling` 512 MiB,
`oci_run_bytes_ceiling` 2 GiB, `attic_bytes_ceiling` 2 GiB,
`stale_run_hours` 1, `worktree_gc_older_than_days` 1,
`worktree_gc_disabled` false, `discovery_max_pages` 20,
`scheduler_lease_ttl_seconds` 60, `worker_lease_ttl_seconds` 600,
`scheduler_transaction_budget_ms` 100, `drain_timeout_seconds` 30,
`backpressure_budget_ms` 5000, `circuit_failure_threshold` 3,
`circuit_backoff_seconds` `[30, 120, 600]`, `circuit_open_interval_seconds`
1800, `circuit_max_degraded_seconds` 86400. A `0` byte-ceiling disables that
ceiling; a `0` retention or GC age is rejected. `worker_lease_ttl_seconds`
(effective floor `max(worker_lease_ttl_seconds, run_timeout_seconds + 60)`;
live admissions renew at third-TTL intervals),
`drain_timeout_seconds`, and `backpressure_budget_ms` must be > 0.
Reserved (parsed, unused): `transcript_max_bytes`, `attic_bytes_ceiling`,
`scheduler_lease_ttl_seconds`, `scheduler_transaction_budget_ms`,
`circuit_backoff_seconds` (still rejects empty lists and zero entries).

## GitHub authentication

A `github_app:` block takes precedence over any static token: installation
tokens post sticky comments and `caduceus-review` check runs as the app.
Key material never lives in YAML.

| Key | Default | Meaning |
|---|---|---|
| `app_id` | required | GitHub App ID, > 0. |
| `private_key_path` | one of the two | `.pem` file; wider than 0600 refused. |
| `private_key_env` | one of the two | Env var holding the PEM. |
| `installation_id` | optional | Pin; resolved per owner when absent. |

Without a `github_app:` block the token chain resolves a PAT:
`CADUCEUS_GITHUB_TOKEN`, then `GITHUB_TOKEN`, then `gh auth token`
(deprecated rung). The `github_token` YAML key is removed.

## Review engine

`review.engine` selects how an admitted review executes:

- `in_process` (default): the engine runs inside the daemon tick, over the
  bare mirror, calling the gateway named by `CADUCEUS_LLM_BASE_URL` with
  `CADUCEUS_LLM_MODEL` and `CADUCEUS_LLM_API_KEY`. A distinct verifier model
  is recommended via `CADUCEUS_LLM_MODEL_VERIFIER`. No `sandbox:` section
  or container engine is used or required.
- `oci`: the review runs `caduceus worker-run` inside the digest-pinned
  `sandbox.image` container (Docker or Podman). A complete `sandbox:`
  section is required; models come from `sandbox.model`, `sandbox.base_url`,
  and `sandbox.verifier_model` instead of the host environment, and the
  in-container LLM key is `CADUCEUS_WORKER_LLM_API_KEY`, carried by
  `sandbox.pass_env` (see below).

## `review:` keys

| Key | Default | Meaning |
|---|---|---|
| `engine` | `in_process` | `in_process` or `oci`. |
| `gate_mode` | `severity_verdict` | Verifier gate regime (see below). |
| `instruction` | `""` | Operator text in the review prompt. |
| `budget_preset` | `recommended` | `recommended`, `frugal`, or `expert`. |
| `token_ceiling` | `20000000` | Per-review token ceiling. |
| `max_changed_files` | `300` | Prep non-deleted file cap (`1..=1000`). |
| `context_window_tokens` | auto (`200000`) | Context window override (`0` disables guard). |
| `limits` | — | Expert overrides (see below). |
| `fork_policy.allow_fork_prs` | `[]` (off) | Repos opted into fork-PR review. |
| `publication_mode` | `update` | Sticky-comment publication mode. |
| `require_ci_pass` | `true` | Hold heads with known-red CI. |
| `cancel_if_merged` | `true` | Cancel a review when its PR merges. |
| `rerun_command` | `/caduceus review` | Trusted re-review command. |
| `draft_pull_requests` | `false` | Review draft PRs. |
| `checks_enabled` | `true` | Advisory check-run lane (see below). |
| `check_conclusions` | see below | Per-outcome Check Run conclusions. |
| `show_spend` | `false` | Token/USD footer on comments. |
| `min_display_confidence` | `40` | Collapse low-confidence findings. |
| `merge_poll_interval_seconds` | `30` | In-flight merge watcher cadence. |
| `tool_batching` | `true` | Batched tool-call path; width `6`. Set `false` for serial. |
| `coverage_token_nudge` | `true` | Nudge only on unseen files under half tool-read. |
| `saturation_clean_exit_guard` | `false` | Block clean exit on unseen files under half read. |
| `usd_ceiling` | unset | Per-review USD ceiling. |
| `usd_rates` | auto | Per-model rate-card override. |
| `usd_pricing_lookup` | follows ceiling | Automatic rates sourcing on/off. |

- `budget_preset`: `frugal` scales walls, halves default ceiling (`10000000`); `expert` keeps
  recommended walls + `limits:` (`rounds`/`calls`/`tokens`/`tool_bytes`); explicit ceiling wins.
- `max_changed_files`: raising the file cap does not by itself cover unseen files; expect
  to raise `token_ceiling` alongside it (raw changed-file listing stays hard-capped at `1000`).
- `context_window_tokens`: precedence is override > gateway `/models` > models.dev > `200000`
  fallback; non-zero values must exceed `24576`, and `0` disables the prompt guard.
- `fork_policy.allow_fork_prs` names watched base repos; every entry must also appear in
  `watched_repos`, and an empty list blocks all fork PRs.
- `publication_mode`: `update` PATCHes one sticky comment, `new_comment` publishes per generation,
  `update_notify_on_change` PATCHes the sticky and adds a fresh comment when the verdict changes.
- `gate_mode`: `severity_verdict` (default) persists confirmed blocking findings at severity when
  evidence resolves and category agrees (confidence display-only above floor). `confidence_bands`
  rolls back to the banded gate (caps below 70%). Unknown values fail load. Under `oci`, a
  mismatched worker gate signal fails as a worker error: roll worker image and host together.
- `require_ci_pass` admits pending or absent CI immediately; `false` admits
  every head. `min_display_confidence` is display-only (no verdict effect).
- `checks_enabled` gates the check lane (App auth, non-fork PR). `check_conclusions` keys:
  `pass_suggestions` (`success`), `execution_error` (`failure`), `pass_warnings`, `partial`,
  `degraded`, `superseded_running` (`neutral`). Values: `success`|`neutral`|`failure` (plus
  `cancelled` on `superseded_running`); unknown keys or values fail load.
- `usd_rates`: auto-sourcing (gateway/models.dev) runs when `usd_pricing_lookup` is on
  (absent follows `usd_ceiling`; `true` works without one). Overrides beat cache and need
  `cache_read` under `usd_ceiling`/`show_spend`; unpriced calls count in `usd_unavailable_n`
  and stamp `degraded_reason` only with a ceiling or lookup `true`.

| `usd_ceiling` | `usd_pricing_lookup` | Lookup |
|---|---|---|
| set | absent | on (unchanged) |
| absent | absent | off; cache files ignored at load |
| absent | `true` | on; fetched/cached pricing applies |
| set | `false` | off; hand-written `usd_rates` only |

## `sandbox:` keys

Required when `review.engine: oci` — or when no `review:` block is present
at all. Not required (and unused) by the in-process engine.

| Key | Default | Meaning |
|---|---|---|
| `engine` | `docker` | `docker` or `podman`. |
| `image` | required | `name@sha256:<64 hex>` digest-pinned. |
| `pull_policy` | `if_missing` | `never`, `if_missing`, `always`. |
| `resources` | see below | Container cpu/memory/pids caps. |
| `network` | `none` | `none` or `unrestricted`. |
| `pass_env` | `[]` | Exact env names; credentials refused. |
| `model` | unset | Worker model (`CADUCEUS_SANDBOX_MODEL`). |
| `base_url` | unset | Worker gateway base URL. |
| `verifier_model` | unset | Requires `model`; falls back to it. |
| `reserved_host_disk_mb` | `2048` | Free-space floor; `0` disables. |
| `stop_timeout_seconds` | `10` | Grace period before SIGKILL. |
| `kill_timeout_seconds` | `5` | SIGKILL escalation window. |
| `reconcile_timeout_seconds` | `60` | Startup reconciliation budget. |

- `image` must be digest-pinned (`v3.0.0`:
  `ghcr.io/jrpbuilds/caduceus-worker@sha256:f2bf8aa303bfff31701d46f934fe2de7a3be95649aed1edbc9dd6fb3b0db3e05`).
- Default `resources`: `{cpus: 2.0, memory_mb: 2048, pids: 256,
  tmpfs_mb: 256, shm_mb: 64}`. Ceilings: `cpus` ≤ 256,
  `memory_mb`/`pids`/`tmpfs_mb`/`shm_mb` ≤ 1048576.
- `network: none` is loopback-only; `unrestricted` is the engine's isolated
  bridge (NAT egress). Host networking is unrepresentable.
- `pass_env` is an explicit operator allowlist matching exact names: GitHub
  and `CADUCEUS_*` credential names are refused at load, while any other
  operator-listed variable (such as worker LLM or cloud keys) is trusted and
  forwarded. Binary-worker review (`caduceus worker-run`) needs
  `pass_env: [CADUCEUS_WORKER_LLM_API_KEY]` (copying `CADUCEUS_LLM_API_KEY`
  when unset) beside `sandbox.model` and `sandbox.base_url`.

## Environment variables

| Variable | Role |
|---|---|
| `CADUCEUS_CONFIG` | Explicit config path (level 1 of resolution). |
| `CADUCEUS_DRY_RUN` | `1`/`true`/`yes` or `0`/`false`/`no`. |
| `CADUCEUS_GITHUB_TOKEN` | PAT; `GITHUB_TOKEN` and `gh auth token` follow. |
| `CADUCEUS_LLM_BASE_URL` | Gateway base for the in-process engine. |
| `CADUCEUS_LLM_MODEL` | Required by the in-process engine. |
| `CADUCEUS_LLM_MODEL_VERIFIER` | Distinct verifier; falls back to model. |
| `CADUCEUS_LLM_API_KEY` | Gateway secret; never in YAML or logs. |
| `CADUCEUS_WORKER_LLM_API_KEY` | OCI worker LLM key, via `sandbox.pass_env`. |

The `CADUCEUS_LLM_*` vars are env-only (no YAML key or default model); unset base URL or model
fails at in-process engine entry. Public gateway hosts require `https`. The OCI engine never
inherits host `CADUCEUS_LLM_*` values; the worker reads `CADUCEUS_WORKER_LLM_API_KEY` (copied
from `CADUCEUS_LLM_API_KEY` when unset) plus `sandbox.model` / `sandbox.base_url`.

## Upgrading a 2.x config

Flat YAML only; unknown fields rejected (`deny_unknown_fields`). No 2.x key mapping: a
removed/renamed 2.x key or the top-level `caduceus:` wrapper fails load with serde's
`unknown field` error. Write a fresh 3.0 file from this page; check with
`caduceus doctor --config-check` (validates YAML syntax/schema, prints LLM/engine advisories;
exit `1` on read/parse/validate failure).

Use a fresh `state_dir`: 3.0 refuses pre-3.0 SQLite stores. Full upgrade path and state move
to `~/.local/state/caduceus` are in [migration.md](migration.md).
