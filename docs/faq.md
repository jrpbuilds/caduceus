# FAQ

**What does Caduceus do?**

Two jobs: (1) opt-in **Auto Review** of PRs in an OCI sandbox with a sticky
PASS/FAIL comment; (2) **implement handoff tickets** labeled `autofix` through
your AI harness. See [Home](../README.md).

**Does Caduceus replace human code review?**

No. Auto Review is a recommendation. Ticket PRs still need a human to merge.
There is no auto-merge.

**How do I turn on Auto Review?**

`executor_mode: oci` + digest-pinned `sandbox:` + `auto_review.enabled: true`.
Run `caduceus doctor` first. By default Caduceus waits for green CI (or no CI)
before reviewing (`require_ci_pass: true`). [Auto Review](auto-review.md).

**Why isn’t my PR reviewing while CI is pending or red?**

With the default CI gate, pending checks defer (`review_skipped_ci_pending`)
and a failing head is skipped durably (`review_skipped_ci_failed`, then
`review_skipped_already_complete`). Push a new head, comment a trusted
`/caduceus review`, or set `require_ci_pass: false` for fire-on-push. Ensure
the PAT can read Checks / Commit statuses. [Troubleshooting](troubleshooting.md).

**What is `require_ci_pass`?**

`auto_review.require_ci_pass` (default `true`) admits a head only when
combined statuses + check runs are green, or when no CI is reported.
`false` restores fire-on-push. [Configuration](configuration.md).

**Why do I need both a PAT and git credentials?**

The PAT is for the GitHub API (poll, labels, comments, PRs). Git push uses
your SSH agent or credential helper. They are separate — do not reuse one for
the other. [Installation](installation.md).

**TrustedHost vs OCI?**

TrustedHost (default) runs the worker on the host and requires
`reduced_containment_acknowledged: true`. Auto Review **requires** OCI.

**Is Caduceus a GitHub App?**

No. Fine-grained PAT today.

**Windows?**

No. Linux tier-1; macOS tier-2 (CI). WSL2 if you must.

**HTTP API / webhooks?**

No. Pull-only. Webhook shims are your code.

**Without Hermes?**

Yes — [Installation](installation.md). Same daemon; you wire cron and set
`worker_command`.

**Database?**

Local state dir. JSON default; SQLite via `caduceus migrate-state --to-sqlite`
(issue queue, meta, and review sidecars into empty tables) — see
[State Recovery](state-recovery.md).

**Two daemons?**

Same host, different state dirs/labels: ok. Same repos from two hosts: no (they
race).

**Why no GitHub token in the worker?**

Security model. Always denied. Worker uses the local clone + context JSON.

**Why was my comment rejected for “caduceus”?**

Only if that substring is in `comment_forbidden_strings` (default `[]`). Fix the
outbound text or the list — see [Troubleshooting](troubleshooting.md).

**Dry-run?**

`dry_run: true` or `CADUCEUS_DRY_RUN=1` — no commit/push/comment/PR/
label/close; writes `.dry-run.md`.

**Investigation tickets?**

Removed. Config key `ticket_label_investigation` fails load. Use `autofix` for
code work and Auto Review for PRs. [Migration](migration.md).

**Corrupt state?**

[State Recovery](state-recovery.md) — never hand-edit.

**Contribute / security?**

[CONTRIBUTING.md](../CONTRIBUTING.md),
[SECURITY.md](../SECURITY.md).
