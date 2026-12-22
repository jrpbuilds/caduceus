# Configuration

Resolution order (first wins):

1. `$CADUCEUS_CONFIG` — explicit YAML path
2. `$HERMES_HOME/config.yaml` under the `caduceus:` key (default
   `HERMES_HOME=~/.hermes`)
3. `~/.config/caduceus/config.yaml` under `caduceus:`

Unknown keys fail load (`deny_unknown_fields`). Changing config takes effect on
the next tick (cron ~2 minutes).

## Keys you will actually touch

| Key | Default | What it does |
| --- | --- | --- |
| `watched_repos` | `[]` | `owner/repo` slugs. Empty = discover everything the token can see. |
| `ticket_label_code` | `autofix` | Issue label for ticket runs. Legacy `🤖 auto-fix` translates at read. |
| `worker_command` | plugin bridge path | Argv for the worker. **Required for standalone.** |
| `worker_parallelism` | `1` | Concurrent workers per tick. |
| `max_issues_per_tick` | `parallelism × 4` | Issue claim budget; `0` = unbounded. |
| `max_reviews_per_tick` | `parallelism × 4` | Review admission budget; `0` = unbounded. |
| `worker_timeout_seconds` | `3600` | Hard kill for hung workers. |
| `poll_interval_seconds` | `120` | Minimum tick cadence. |
| `state_dir` | `$HERMES_HOME/caduceus-state` | All daemon-owned artefacts. |
| `workdir_base` | `~/projects` | Parent of pre-cloned repos (`<owner>/<repo>` + `origin`). |
| `executor_mode` | `trusted_host` | `trusted_host` or `oci`. |
| `reduced_containment_acknowledged` | `false` | Must be `true` for TrustedHost. |
| `dry_run` | `false` | No commit/push/comment/PR/label/close; writes `.dry-run.md`. |
| `github_token` | `null` | Prefer env: `CADUCEUS_GITHUB_TOKEN` / `GITHUB_TOKEN` / `gh auth token`. |
| `state_backend` | `json` | `json` or `sqlite` (`migrate-state --to-sqlite`). |

Minimal interesting config:

```yaml
caduceus:
  watched_repos:
    - acme/widgets
  worker_parallelism: 2
  dry_run: true
```

## Labels

| Label | Role |
| --- | --- |
| `autofix` (or `ticket_label_code`) | Code / handoff tickets |
| `autoreview` | Reserved; **inert** — does not enable review |

Investigation labels / `ticket_label_investigation` are removed; that key fails
config load. Create the ticket label:

```bash
gh label create "autofix" --repo OWNER/REPO --color 7C3AED \
  --description "Triggers Caduceus code automation"
```

## Sandbox (OCI)

Required when `executor_mode: oci` (and for Auto Review):

```yaml
caduceus:
  executor_mode: oci
  sandbox:
    engine: docker            # or podman
    image: "registry.example.com/caduceus-worker@sha256:<64-hex>"
    pull_policy: if_missing   # never | if_missing | always
    resources: { cpus: 2.0, memory_mb: 2048, pids: 256, tmpfs_mb: 256, shm_mb: 64 }
    network: none             # none | unrestricted (never host)
    pass_env: []
    reserved_host_disk_mb: 2048  # free-space floor; 0 disables watchdog
```

- `network: none` — loopback only (default).
- `network: unrestricted` — engine bridge. Host networking
  (`--network host`) is unrepresentable.
- `reserved_host_disk_mb` — free-space floor in MB across state / repo /
  OCI output filesystems (default `2048`). `0` disables the host
  disk-pressure watchdog (no sampling, no enforcement).

Digest-pin the image (`@sha256:<64 lowercase hex>`). Build the reference
image locally from
[`plugin-assets/worker-reference-image/`](https://github.com/jrpbuilds/caduceus/tree/main/plugin-assets/worker-reference-image),
or use a published digest from
`ghcr.io/jrpbuilds/caduceus-worker-reference` (released on `v*`
tags; digest is echoed into release notes). Enforceable baseline:
[OCI certification](certification/oci-certification.md).
Run `caduceus doctor` before enabling.

## Auto Review

```yaml
caduceus:
  executor_mode: oci
  sandbox:
    image: "registry.example.com/caduceus-worker@sha256:<64-hex>"
  auto_review:
    enabled: true
    require_ci_pass: true     # default — wait for green CI (or no CI)
    cancel_if_merged: true    # default — cancel reviews when the PR merges
    merge_poll_interval_seconds: 30  # in-flight merge watcher; must be > 0
    draft_pull_requests: false
    rerun_command: "/caduceus review"
    publication_mode: update    # update | new_comment
    fork_policy:
      allow_fork_prs: []        # watched base repo slugs; empty = no forks
```

- `require_ci_pass` (default `true`) admits a PR head only when combined
  commit statuses + check runs are green, or when no CI is reported at
  all. Pending checks defer; a failing SHA is recorded and skipped
  until a new head or a trusted `/caduceus review`. Set
  `require_ci_pass: false` to restore fire-on-push.
- `cancel_if_merged` (default `true`) quietly skips or cancels a review
  when its PR merges after admission (pre-dispatch, in-flight watcher,
  finalize backstop). Set `false` to restore publish-on-merge.
- TrustedHost + `auto_review.enabled: true` fails at load.

Operator guide: [Auto Review](auto-review.md).

## Environment variables (operator)

| Var | Role |
| --- | --- |
| `CADUCEUS_CONFIG` | Config path |
| `HERMES_HOME` | Hermes root |
| `CADUCEUS_DRY_RUN` | `1`/`true`/`yes` or `0`/`false`/`no` |
| `CADUCEUS_GITHUB_TOKEN` / `GITHUB_TOKEN` | API token (after config) |

Doctor canary overrides are documented in
[docs/cli.md](cli.md).

<details>
<summary><strong>Reference — fields you rarely touch</strong></summary>

| Key | Default | Meaning |
| --- | --- | --- |
| `log_path` | `<state_dir>/processor.log` | Daemon log |
| `worker_instruction` | `""` | Optional text injected into the worker prompt |
| `http_timeout_seconds` | `60` | Per GitHub request |
| `git_timeout_seconds` | `300` | Per git subprocess |
| `transcript_max_bytes` | `10 MiB` | Worker transcript cap |
| `run_retention_days` | `30` | Retention for backups / run artefacts |
| `stale_run_hours` | `1` | Claim reaper threshold |
| `worktree_gc_older_than_days` | `1` | Auto GC age |
| `worktree_gc_disabled` | `false` | Disable auto GC |
| `archive_on_retry` | `false` | Archive failed worktree to attic |
| `attic_retention_days` | `30` | Attic prune age |
| `max_retries_per_issue` | `3` | Worker-failure budget |
| `retry_backoff_seconds` | `300` | Backoff between worker failures |
| `remove_label_on_completion` | `true` | Strip trigger label on success |
| `feedback_author_allowlist` | `[]` | Trusted logins/IDs for `/caduceus review` |
| `comment_ignore_patterns` | `[]` | Regexes on comment author logins |
| `comment_forbidden_strings` | `[]` | Public-voice reject list (outbound) |
| `worker_env_allowlist` | curated | Extra env for worker; GitHub tokens always denied |
| `api_base` | `https://api.github.com` | GitHub.com or GHES only |
| `git_author_name` / `git_author_email` | host git → fallback | Commit identity |
| `discovery_max_pages` | `20` | API pagination cap |
| `repo_storage_root` | `<state_dir>/repos` | Mirrors / worktrees |
| `scheduler_lease_ttl_seconds` | `60` | Tick lock TTL |
| `worker_lease_ttl_seconds` | `600` | Worker lease TTL |
| `scheduler_transaction_budget_ms` | `100` | Max scheduler transaction time |
| `drain_timeout_seconds` | `30` | Graceful drain |
| `backpressure_budget_ms` | `5000` | Wait for pool permit before PoolSaturated |
| `circuit_failure_threshold` | `3` | Circuit breaker |
| `circuit_backoff_seconds` | `30, 120, 600` | Circuit backoff stages |
| `circuit_open_interval_seconds` | `1800` | Open → half-open |
| `circuit_max_degraded_seconds` | `86400` | Max degraded window |

Sandbox nested fields (`engine`, `image`, `pull_policy`, `resources`, `network`,
`pass_env`, timeouts, `reserved_host_disk_mb`) are validated when `sandbox:` is
present. See
[OCI certification](certification/oci-certification.md)
for the enforceable baseline.

</details>
