# Review test fixtures + harnesses (issue #327)

Shared fixtures and harnesses for the Auto Review test suite. Spec:
`docs/architecture/auto-review.md` §4.4, §15, §16.

## Inventory

### `tests/fixtures/pr/*.json` — GitHub PR fixture set

Hand-authored JSON bodies matching `src/github/pr.rs`'s
`PullRequestDetail` wire shape (all-optional fields, `head.repo: null`
legal). Consumed via `include_str!` + `MockGitHub` mounts
(`tests/fixtures/github.rs`: `mount`, `mount_paged`, `mount_etag`,
`mount_status`, `mount_with`).

| DAR row | Fixture | Mount |
|---|---|---|
| open, non-draft, new SHA | `open.json` | `mount` |
| draft | `draft.json` | `mount` |
| fork (`head.repo != base.repo`) | `fork.json` | `mount` |
| closed | `closed.json` | `mount` |
| merged | `merged.json` | `mount` |
| `head.repo: null` (deleted head) | `nullable-head-repo.json` | `mount` |
| head moved since last poll | `force-pushed.json` | `mount` (new SHA vs persisted) |
| paginated list | `paginated-1.json`, `paginated-2.json` | `mount_paged` |
| malformed response | `malformed.json` | `mount` |
| rate-limited | `rate-limited.json` | `mount_status(429)` |

The daemon's PR list call is `GET /repos/{owner}/{repo}/pulls?state=all&per_page=100&sort=updated`
(`src/github/pr.rs` `list_pull_requests`); it follows `Link: rel="next"`
and caps pages. `mount_paged` matches page 1 with
`query_param_is_missing("page")`, so the daemon's extra query params
(`state`, `per_page`, `sort`) do not interfere with page routing (R4).

### Review worker harness — now the Rust `FakeExecutor`

The former `tests/fixtures/review_harness.py` subprocess harness
was deleted in P6-4 (#959) with the worker supervisor. Its
contract — assert the rendered `worker-prompt.md` §1–§6 order,
inject the daemon's `ReviewResult v<N>` version, write the
scripted `worker-result.json` (`pass` / `fail` / `inconsistent` /
`malformed` / `oversized`) — is replicated in-process by
`FakeExecutor` in `tests/review/lifecycle_harness.rs` and pinned
by the Rust lifecycle suite. The Python self-test that drove the
subprocess (`tests/unit/review_harness_self_test.py`) was retired
with it; there is no subprocess left for it to drive.
