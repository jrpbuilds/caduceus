# The Bridge

Integration surface between Caduceus and your AI harness.

Setup seeds `~/.hermes/caduceus/worker-bridge.py` (never overwritten on update;
may write a sibling `.new`). Prefer the small harness hook:

1. Copy `plugin-assets/caduceus_harness.py.example` →
   `$HERMES_HOME/caduceus/harness.py`
2. Implement `run_task(ctx)` returning the harness argv
3. Parent bridge loads it, runs inside the worktree, synthesizes
   `worker-result.json` when needed

Legacy full-bridge edits via `invoke_harness(...)` still work.

Re-seed (`hermes caduceus setup`) before enabling Auto Review — older bridges
fail closed on the PR env contract.

## Two work targets

| Mode | Marker | Result |
| --- | --- | --- |
| Issue / ticket | (no `CADUCEUS_WORK_TARGET`) | Issue `worker-result.json` |
| PR review | `CADUCEUS_WORK_TARGET=pr` | `ReviewResult` at `CADUCEUS_RESULT_PATH` |

### Shared env

| Variable | Meaning |
| --- | --- |
| `CADUCEUS_CONTEXT_JSON` | Structured run context |
| `CADUCEUS_RUN_ID` | Run id / transcript name |
| `CADUCEUS_WORKTREE_PATH` | Isolated worktree |
| `CADUCEUS_RESULT_PATH` | Where to write the result file |

### Issue path

| Variable | Meaning |
| --- | --- |
| `CADUCEUS_ISSUE_*` | number, title, body, repo, labels JSON |
| `CADUCEUS_BRANCH_NAME` | Daemon-owned branch — read only |

### PR path

| Variable | Meaning |
| --- | --- |
| `CADUCEUS_WORK_TARGET` | `pr` |
| `CADUCEUS_PR_NUMBER` / `CADUCEUS_PR_REPO` | PR identity |
| `CADUCEUS_PR_BASE_SHA` / `CADUCEUS_PR_HEAD_SHA` | Frozen SHAs |

Plus `worker_env_allowlist` / defaults (`PATH`, `HOME`, `OPENAI_*`, …). **GitHub
tokens are always denied** (`GITHUB_TOKEN`, `CADUCEUS_GITHUB_TOKEN`, `GH_TOKEN`,
…) — not configurable.

## OCI filesystem contract

Inside an OCI worker there are exactly three writable locations:

| Mount | Role |
| --- | --- |
| `/workspace` | Read-write bind of the host worktree |
| `/output` | Read-write bind of `<state_dir>/oci-runs/<run_id>/output` |
| `/tmp` | Bounded writable tmpfs |

Every other path is read-only or inaccessible. Do not depend on writing
elsewhere. Normative detail:
[`src/worker/worker_contract.rs`](../src/worker/worker_contract.rs).

## Issue result (`worker-result.json`)

```json
{
  "status": "success",
  "summary": "Markdown for the PR body",
  "commit_message": "fix(component): description",
  "pull_request_title": "fix(component): description"
}
```

Validation (daemon rejects otherwise):

- `status` must be `"success"` for a successful finalize path.
- Unknown top-level fields rejected (`deny_unknown_fields`).
- File capped at **1 MiB**; opened `O_NOFOLLOW` as a regular file.
- `summary` ≤ 64 KiB; `commit_message` / `pull_request_title` ≤ 256
  characters; title is one line with no control characters.
- Optional `artifacts` map: ≤ 100 entries, keys ≤ 128 chars,
  non-empty, control-free.

## Review result

PR path requires a review-shaped document (schema enforced by the
daemon): `schema_version`, execution `status`, and (on success)
`review.verdict` / findings. File capped at **4 MiB**. See
[docs/auto-review.md](auto-review.md)
and `src/worker/review_prompt.rs`.

**No issue-path fallback:** a missing result file on the PR path is an
execution failure. Verdict consistency rules (e.g. `fail` iff at least
one Blocking finding) are enforced at ingress; every rejection is a
worker-attributable execution failure.

## Exit codes

- `0` — success; daemon reads the result file and finalizes.
- Non-zero — failure; transcript captured; retry budget applies (issue path). Do
  not retry inside the bridge.

## Must not

- Write into `<state_dir>`
- Create or rename git branches
- Call the GitHub API (no token)
- Install signal handlers or daemonize children
- Retry the harness internally
- Modify tracked files or daemon control files on a PR review run
  (`worker-prompt.md`, `review-worktree.json`) — that is a terminal
  mutation violation (`NeedsAttention`)
