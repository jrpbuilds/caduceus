# PR lifecycle test harness

```bash
cargo test --locked --test lifecycle_test
```

The [lifecycle tests](../../tests/review/lifecycle_test.rs) run the same PR review
on JSON and SQLite. Wiremock records every GitHub request, including unmatched routes.

## What the test proves

1. **Discovery** admits an eligible PR (`owner/r#7`, head `B`) and
   assigns generation 1.
2. **Claim + dispatch** runs the in-process `FakeExecutor`, which
   reads the prompt the daemon rendered, asserts the prompt
   section order, and writes the scripted result file
   (`<worktree>/worker-result.json`). The verdict is scripted FAIL.
3. **Finalizer** publishes the FAIL verdict as a sticky comment.
4. **Head moves** from `B` to `C` after a force-push. Discovery observes a stale SHA
   and admits generation 2.
5. **Re-review** produces a scripted PASS. The finalizer updates the same comment.
   The store retains two history rows with distinct run IDs and one `sticky_comment_id`.

The complete sequence of non-GET requests across both revisions must match this table.
Any extra method or path fails the test, including a merge attempt at
`PUT /repos/owner/r/pulls/7/merge`.

| Phase | Method | Path |
|---|---|---|
| FAIL publication | POST | `/repos/owner/r/issues/7/comments` |
| PASS publication | PATCH | `/repos/owner/r/issues/comments/4242` |

The PATCH targets the ID returned by the POST. Both backends then list the same head again.
Discovery skips the completed revision. The queue, history, review state and write sequence
stay unchanged, with no finalization due.

When generation 2 completes first, generation 1 stays in
history and its stale finalization emits `review_publication_suppressed_stale_generation`
without making any HTTP request.

In the separate retry case a 500 on create leaves the row at `FailedRetryable` with
persisted backoff. The only writes are the failed POST and one successful POST on
resume. Both use the same durable worker result.

## Harness design

| Component | Implementation |
|---|---|
| GitHub API | [Wiremock fixture](../../tests/fixtures/github.rs) |
| Git origin | real local bare remote (`file://`), real commits, real merge-base |
| Daemon dispatch | `run_review_claim_for_tests` with mirror, worktree, diff, prompt and digest |
| Executor | in-process [`FakeExecutor`](../../tests/review/lifecycle_harness.rs) |
| Worker | the fake's scripted result writer (no subprocess) |
| Finalizer | `poll_publication_step_for_tests` / `finalize_review` |
| Store | `ReviewStore::open` (JSON) / `ReviewStore::open_sqlite` (SQLite) |

### Why the executor deviates from `Services::production`

`Services::production` builds the OCI executor, which needs a real
container engine. The harness instead implements `Executor` with an
in-process fake that replicates the worker result contract: it
asserts the real prompt's section order and
schema version, then writes the scripted result document
(`pass` / `fail` / `inconsistent` / `malformed` / `oversized`,
selected per claim via `worker_cfg(kind)` → the fake's shared kind
cell). Dispatch, finalizer, store, and
publication still run the real production code.

### Why the wire SHAs are real commits

The wire fixtures (`tests/fixtures/pr/open.json`,
`force-pushed.json`) carry literal SHAs (`bbbb2222…`, `cccc3333…`)
that do not exist in the local remote. The harness builds the bare
remote FIRST, then injects the real commit SHAs (`base`/`mid`/`tip`)
into the wire rows, so admission's SHA-anchored fetches and
`git merge-base` work against the real mirror.

### Re-mount semantics

wiremock serves the first matching mount when priorities tie. The
force-push re-mount therefore uses wiremock priority `1`
(`mount_status_priority`, added to `tests/fixtures/github.rs`) so the
newer `/pulls` body beats the original default-priority mount. The
publish-failure recovery mount uses the same priority mechanism.

## Test list

| Test | Backends | Coverage |
|---|---|---|
| `lifecycle_json` / `lifecycle_sqlite` | one each | FAIL→PASS and same-head poll |
| `lifecycle_out_of_order` | both | B-before-A suppression |
| `lifecycle_same_sha_repoll` | both | zero new admissions on same-SHA re-poll |
| `lifecycle_publish_failure_resume` | both | resume publishes without a model re-run |
