# Release Notes

## Unreleased — 3.0 development

### Default state directory moved (P6-1/L5)

Configs without an explicit `state_dir` now default to
`~/.local/state/caduceus` instead of `~/.hermes/caduceus-state`.
Operators who relied on the old default must either set `state_dir`
explicitly or move their state directory; an explicit `state_dir`
is unaffected.

### Issue queue store removed — point of no return (P6-3b, #958)

The SQLite schema bumps to v13 and drops the issue-queue tables
(`queue_entries`, `claims`); the `caduceus queue` CLI, the
`migrate-state --from` JSON import, and the queue sections of
`caduceus status` are deleted with them. Keeper tables
(checkpoints, review state, OCI runs) are untouched and survive
the upgrade in place.

A pre-P6-3b binary refuses a v13 store, so this upgrade cannot
be rolled back by downgrading the binary: back up `state.db`
before upgrading. Legacy `state.json` and `claims/` files are
inert fossils that are never read and may be deleted.

### TrustedHost executor and `worker_command` removed (P6-4, #959)

The trusted-host subprocess executor, the worker supervisor
(`caduceus __worker-supervisor`), and the `executor_mode`,
`reduced_containment_acknowledged`, `worker_command`, and
`worker_env_allowlist` config keys are deleted. Review runs through
one of two engines: `in_process` — the default whenever a `review:`
block is present, running the engine in the daemon against the
configured LLM gateway with no `sandbox:` section — or `oci`, which
runs `caduceus worker-run` inside a digest-pinned `sandbox.image`
and requires a `sandbox:` section. A config still carrying any
deleted key fails load with a named migration message
(`executor_mode: trusted_host` keeps its special message);
`caduceus doctor --config-check` lists them before you upgrade.

No schema bump: the `oci_runs.worker_command_sha256` column is
retained and now carries a sentinel digest until the next schema
bump drops it.

The `caduceus doctor --canary-command` flag is deleted with the
worker argv it fed; the diagnostic canary runs the configured
image entrypoint.

### Config cut: removed and renamed keys hard-fail; wrapper cut (P6-6, #961)

Fourteen removed keys — `archive_on_retry`, `attic_retention_days`,
`comment_ignore_patterns`, `executor_mode`, `github_token`,
`git_author_email`, `git_author_name`, `max_issues_per_tick`,
`reduced_containment_acknowledged`, `remove_label_on_completion`,
`ticket_label_code`, `worker_command`, `worker_env_allowlist`, and
`workdir_base` — fail load, one named message per key with no
fallback dual-read (`executor_mode: trusted_host` keeps its special
message; `github_token` keeps its Phase 3 rung message).

Of the removed keys, `workdir_base` changes where clones live:
review worktrees are created under `repo_storage_root` (default
`<state_dir>/repos`), and watched-repo clones default to
`~/projects/<owner>/<repo>` — a derived root the config can no
longer move.

The renames are enforced the same way: `auto_review` → `review`
(the section's presence enables review; there is no `enabled` key),
`worker_timeout_seconds` → `run_timeout_seconds`,
`max_retries_per_issue` → `max_attempts_per_review`,
`worker_instruction` → `review.instruction`, and the top-level
`caduceus:` wrapper heading is cut (flatten the file; nested
sections such as `review:`, `sandbox:`, and `github_app:` are
unchanged). A config still carrying any of these fails load with a
named migration message; `caduceus doctor --config-check` lists
every finding so the file can be fixed from the checklist.

Rollback envelope for the config cut: keep your pre-upgrade config
file and restore it together with the prior binary. Configs are
plain YAML, so no conversion tooling is needed in either direction
— but note the schema bump above (P6-3b): a pre-3.0 binary refuses
a v13 store, so a downgrade also needs the pre-upgrade `state.db`
backup. In-place downgrade of a live v13 store is not possible.

## 1.0.0 (in-tree, 2026-08-08) — Auto Review available, Investigation deprecated

Version 1.0.0 was finalized in-tree on 2026-08-08 and never published as a
Git tag or GitHub release. The notes below describe that tree for operators
who ran builds from `main` before v2.0.0.

### Auto Review (new)

- Automated PR code review on every eligible PR revision in watched
  repositories. Canonical spec:
  [docs/architecture/auto-review.md](architecture/auto-review.md).
- Requires OCI execution (`executor_mode: oci` + `sandbox:` block with
  a digest-pinned image). Run `caduceus doctor` to check readiness.

### OCI-only behaviour change for default installs

Default installs run TrustedHost. Auto Review is rejected at config
load with an actionable error when `auto_review.enabled: true` is set
without OCI:

```text
auto_review.enabled requires OCI execution: set executor_mode: oci
and provide a valid sandbox: section (digest-pinned image).
TrustedHost offers no containment for reviewing untrusted PR
content. Run `caduceus doctor` or see the configuration docs
```

This is a deliberate behaviour change for default installs (DAR §6.3).

### Investigation deprecated

Investigation remained active but deprecated; admissions carried
deprecation warnings. Removed in v2.0.0 (see below).

### Label standardisation (#291)

- Canonical labels: `autofix` (code tickets), `autofix-investigate`
  (investigation, removed in v2.0.0), `autoreview` (reserved-inert in
  Phase 1 — no daemon code polls it and no dispatch effect).
- Legacy emoji labels (`🤖 auto-fix`) are translated at read time to
  the canonical name with a one-time warning.

## 2.0.0 — Investigation removed (first published release)

Investigation is no longer an active feature. The `autofix-investigate`
trigger label, the `ticket_label_investigation` config key, the
investigation worker prompt, and the investigation finalization route
are all gone. Only `autofix` (code tickets) and Auto Review (`auto_review`)
admit work.

### Config key removed

`ticket_label_investigation` was removed. A config that still carries
the key **fails to load** with serde's generic `unknown field` error
(the same error any other unrecognized config key produces). Remove
the key; `auto_review:` is the supported replacement — see
`docs/architecture/auto-review.md`.

Remove the key from your config file. There is no replacement value to
set; investigation work is replaced by
[Auto Review](architecture/auto-review.md), which is enabled with an
`auto_review:` block (`enabled: true`) and requires OCI execution.

### `autofix-investigate` label removed

The daemon no longer polls the `autofix-investigate` label and rejects
any attempt to admit an investigation ticket at the store level
(`investigation_admission_rejected` audit event). Delete the label from
your repositories, or leave it — it is inert.

### Startup reconcile pass (direct-upgrade callout)

**Operators upgrading directly from pre-1.0.0 to 2.0.0** (skipping the
1.0.0-era binary): store open terminates and archives any non-terminal
investigation entry (`review_migration_terminated_investigation`);
nothing is silently dropped.

Concretely, on the first open after upgrade every non-terminal
investigation queue entry (queued, in-progress, or awaiting-review) is:

1. moved to the `skipped` phase, with `last_error` naming this removal
   (`investigation removed in v2.0.0 (#331); terminated by the startup
   reconcile pass — no work was executed`),
2. archived through the standard audit seam
   (`investigation_archived`, `source=reconcile/startup`), and
3. reported with the operator-visible termination event
   (`review_migration_terminated_investigation`, WARN level, carrying
   the repo, issue, and the phase the row had before termination).

The pass is idempotent: a re-open terminates 0 rows. It is independent
of the schema migration chain, so it behaves identically for pre-1.0.0 →
2.0.0, 1.0.0-era → 2.0.0, and stores that were migrated while the
1.0.0-era binary was running. See [migration.md](migration.md) for the
full upgrade procedure and how to re-file terminated work.

### Retained for compatibility (not an oversight)

The following survive **only** so older persisted state keeps loading.
They are terminal-never-admitted; no production path creates new
values:

- `TicketType::Investigation` (queue rows),
- the `FinalizationStage::InvestigationReady` /
  `InvestigationCommented` variants (checkpoints),
- the `investigation` field in `worker-result.json` (ignored on read),
- the `proposed_investigation_comment` field in dry-run preview
  reports (always `null`).

Each carries a pointer to the removal checklist in
`src/state/queue/legacy_investigation.rs`. They can be deleted in the
earliest release with no supported upgrade path from a pre-2.0.0 store.
