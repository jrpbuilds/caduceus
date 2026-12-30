# Changelog

All notable changes to Caduceus are documented here. The format is
based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning 2.0.0](https://semver.org/).

## [Unreleased]

## [3.0.0] - 2026-12-30

Caduceus 3.0 is a standalone, pull-only, review-only daemon for GitHub
pull requests: it reviews PRs and nothing else. The upgrade from 2.x is
a clean slate and one-way — start with a fresh `state_dir` and a fresh
flat YAML config, validate it with `caduceus doctor --config-check`, and
follow [docs/migration.md](docs/migration.md). JSON is the default state
backend; SQLite installs should back up `state.db`.

### Breaking

- **Caduceus is review-only: the issue queue and ticket path are
  removed.** The issue-queue store, the `caduceus queue` CLI, the
  `migrate-state --from` JSON import, and the queue sections of
  `caduceus status` are deleted, and the `autofix` label is no longer
  polled (it is inert). The ticket-family config keys
  (`ticket_label_code`, `max_issues_per_tick`,
  `remove_label_on_completion`, `archive_on_retry`,
  `attic_retention_days`, `comment_ignore_patterns`) fail load as
  unknown fields. Legacy `state.json` and `claims/` files are never read
  and can be deleted.
- **SQLite starts clean at schema v1 — pre-3.0 stores are refused.** The
  schema is reset to v1 with zero legacy migrations and no `checkpoints`
  table. A 3.0 binary fails closed, without mutating the file, on any
  pre-3.0 store: schema v2..=v13, or a legacy v1 store carrying the
  deleted `queue_entries`, `claims`, `checkpoints`, or
  `circuit_breakers` tables. A pre-3.0 binary cannot safely open a 3.0
  v1 store either, so **this is a point of no return**: use a fresh
  `state_dir` and keep the old `state.db` as the backup. JSON review
  sidecars can still be imported with
  `caduceus migrate-state --to-sqlite`.
- **Internal and CLI schema versions reset to their first value.**
  Capture records, the pricing cache, prep bundles, and the heartbeat
  file are version `1`; `status --json` reports `"1.0.0"` and
  `review --json` reports `"review/1.0"`. Consumers that matched on
  older values must accept these.
- **Pre-2.0.0 investigation shims and `ReviewResultV2` are removed.**
  `TicketType::Investigation`, `FinalizationStage::InvestigationReady` /
  `InvestigationCommented`, the `investigation` field of
  `worker-result.json`, and `proposed_investigation_comment` are gone;
  legacy files carrying them are rejected under `deny_unknown_fields`.
- **The trusted-host executor and `worker_command` are removed.** The
  trusted-host subprocess executor, the hidden `__worker-supervisor`
  command, the `doctor --canary-command` flag, and the `executor_mode`,
  `reduced_containment_acknowledged`, `worker_command`, and
  `worker_env_allowlist` config keys are gone. Review now runs through
  one of two engines selected by `review.engine`: `in_process` (the
  default) runs the review engine inside the daemon against the
  configured LLM gateway and needs no `sandbox:` section, while `oci`
  (opt-in) runs `caduceus worker-run` inside a digest-pinned
  `sandbox.image` and requires a `sandbox:` section. A config still
  carrying any deleted key fails load as an unknown field.
- **Configuration is flat YAML; removed and renamed 2.x keys
  hard-fail.** Flat YAML is the sole config format and the 2.x
  key-mapping scanner is removed, so a wrapped `caduceus:` file or a
  removed or renamed 2.x key fails load directly under
  `deny_unknown_fields` — write a fresh 3.0 config instead of patching a
  2.x one. Nested sections such as `review:`, `sandbox:`, and
  `github_app:` keep their shape. Removed with no replacement:
  `archive_on_retry`, `attic_retention_days`, `comment_ignore_patterns`,
  `executor_mode`, `github_token`, `git_author_email`,
  `git_author_name`, `max_issues_per_tick`,
  `reduced_containment_acknowledged`, `remove_label_on_completion`,
  `ticket_label_code`, `worker_command`, `worker_env_allowlist`, and
  `workdir_base`; `github_token` is gone because tokens never belong in
  YAML — authenticate with a `github_app:` block or
  `CADUCEUS_GITHUB_TOKEN`. Renamed: `auto_review` → `review` (the
  block's presence enables review; there is no `enabled` key),
  `worker_timeout_seconds` → `run_timeout_seconds`,
  `max_retries_per_issue` → `max_attempts_per_review`, and
  `worker_instruction` → `review.instruction`. With `workdir_base`
  gone, review worktrees live under `repo_storage_root` (default
  `<state_dir>/repos`) and watched-repo clones default to
  `~/projects/<owner>/<repo>`.
- **The default `state_dir` moved to `~/.local/state/caduceus`**
  (previously `~/.hermes/caduceus-state`). An explicit `state_dir` is
  unaffected; operators relying on the old default must move their state
  or set `state_dir` explicitly.
- **`$HERMES_HOME/config.yaml` is no longer a configuration source.**
  Move the config to `~/.config/caduceus/config.yaml` (flattened) or
  point `CADUCEUS_CONFIG` at the existing file.

### Added

- **In-process review engine (`review.engine: in_process`, the
  default).** Reviews run inside the daemon against daemon-owned bare
  mirrors: read-only repo tools with hard read caps, a deterministic
  static pass (conflict markers, private-key blocks, cloud-credential
  and credential-assignment patterns, with snippets redacted), a
  budget-capped three-lane LLM finder (correctness, security,
  performance), evidence dedupe, and a blinded verifier — a fresh
  context that re-reads the cited code — gating what publishes. The
  result lands as a `PASS`/`FAIL` sticky PR comment plus an advisory
  `caduceus-review` Check Run. The LLM client requires an explicit
  `CADUCEUS_LLM_BASE_URL`; there is no silent provider or model
  default.
- **OCI engine (`review.engine: oci`, opt-in).** `caduceus worker-run`
  runs the review engine inside the sandbox container from a
  host-written input envelope and writes a bound result envelope the
  host validates as untrusted input — a 10 MiB pre-parse cap, strict
  duplicate-key rejection, run-id/head binding, capture-coherence
  bounds, and a host re-scrub before anything persists. Tool-result
  redaction stays host-side in OCI mode (#712).
- **GitHub App authentication.** A `github_app:` block (App id plus
  private-key path or env var) authenticates the daemon as an
  installation; with an empty `watched_repos`, the daemon reviews the
  repos the App is installed on. A 401 on an App-authenticated POST
  re-mints the installation token and replays the request exactly once
  (#706). `CADUCEUS_GITHUB_TOKEN` remains the PAT path.
- **`caduceus doctor --config-check`.** Validates the flat 3.0 YAML
  syntax and schema and prints live LLM and engine advisories
  (`CADUCEUS_LLM_MODEL` unset, cleartext HTTP with an API key, the egress
  origin, verifier equal to finder), without live GitHub auth or state
  directories; it exits non-zero when the file fails to read, parse, or
  validate.
- **`caduceus logs [--lines N] [--follow]`.** The binary now prints the
  daemon log tail and can follow it live; the path comes from `log_path`
  (default `<state_dir>/processor.log`).
- **`caduceus run --loop` and `per_repo_parallelism` (#578).** `--loop`
  keeps ticking in-process (paced by `poll_interval_seconds`, graceful
  bounded shutdown) instead of one tick per invocation;
  `per_repo_parallelism` (default `1`) caps concurrent reviews per
  repository alongside the global `worker_parallelism` pool, so
  distinct same-repo revisions can overlap.
- **USD spend governance.** `review.usd_ceiling` bounds per-review
  estimated spend at standard rates, enforced at stage launch and
  before the verifier gate. Rates resolve per model from explicit
  `review.usd_rates` overrides, else the gateway's models catalog
  (fetched at load/tick and cached under the state dir), else the
  public models.dev registry (keyless, cached, refreshed weekly);
  OpenRouter-shaped catalogs, including tiered overrides, are
  understood (#822, #823). `review.usd_pricing_lookup` (default:
  whether `usd_ceiling` is set) gates those automatic gateway and
  registry fetches and the stale-cache merge at load; every
  token-bearing response left unpriced is counted in
  `usd_unavailable_n` on run metadata and captures, and the flag
  rides the OCI worker envelope (#971). A stage model that resolves
  from no source while a ceiling is set refuses load naming the
  model. `caduceus doctor` shows per-model pricing-source rows and
  warns when the verifier resolves to the finder model (#779).
- **Spend footer.** With `review.show_spend: true` (default off), the
  sticky comment footer shows pooled judged spend against the ceiling
  (`Cost $X / $Y`) plus a pooled tokens line, and the per-stage table
  gains Cached, Tools, and Cost USD columns; a stage leg with no
  recorded tool-call count renders `—`, never 0 (#658, #811, #827).
- **Diff-size bucketed budgets.** Prep measures files and churn and
  picks one of four budget buckets (B0–B3); token walls are rated from
  measured burn (2.2M–5.3M by bucket) under a 6M per-review token
  ceiling. `review.budget_preset` (`recommended` | `frugal` | `expert`)
  scales the budgets; `expert` honours per-field overrides in
  `review.limits` (`rounds`/`calls`/`tokens`/`tool_bytes`).
- **Shared finder token pool and priority sampling (#632).** Finder
  lanes share one per-review token pool with a wrap-up nudge at 75% and
  a drain-stop that attributes the stop to the pool, not the lane.
  Large preps order reviewable files by priority (hunk-bearing first,
  churn descending, production code before tests and docs) and never
  report sampled scope as clean coverage. The mid-review coverage
  nudge is opt-in via `review.coverage_token_nudge` (default off).
- **LLM-scoped circuit breaker (#615).** Review dispatch checks a
  circuit row keyed by the LLM gateway origin, so a failing gateway
  pauses reviews for every repo instead of burning retries; recovery
  is found by automatic probes.
- **Honest degraded publishing.** A review where no finder lane
  succeeded no longer refuses to publish: it posts an explicit partial
  naming every lane's failure class, and findings a failed lane already
  produced are salvaged, marked provisional, and never
  verifier-confirmed.
- **`review.publication_mode: update_notify_on_change`.** Third
  publication mode alongside `update` and `new_comment`: keeps the
  single sticky comment and publishes one fresh notify comment when
  the verdict changes.
- **RPM and deb packages with systemd units.** `packaging/` builds RPM
  (Fedora) and deb (Ubuntu) packages that install a systemd unit
  running `caduceus run --loop`; CI builds and smoke-tests both
  packages on `packaging/` or `Cargo.toml` changes to `main`. The
  release binary comes from a digest-pinned Rocky Linux 9 (EL9)
  builder with a glibc 2.34 floor (`packaging/el9/build-binary.sh`),
  `packaging/rpm/build-rpm.sh` stages and drives `rpmbuild`, and
  `packaging/sign-packages.sh` signs the RPM (embedded), the deb,
  and `SHA256SUMS` (detached) with one GPG key (#1026, #1027).
- **Operator docs regenerated for 3.0.** Install, configuration,
  operations, recovery, CLI reference, GitHub App setup, migration, and
  auto-review guides rewritten against the shipped daemon.
- **Severity-verdict verifier gate (`review.gate_mode` default
  `severity_verdict` with `confidence_bands` rollback) (#1171).**
  Verifier-confirmed blocking findings publish at their severity when
  the evidence resolves and the category agrees — confidence is
  display-only above the drop floor — and the OCI host fails closed on
  mismatched worker gate signals.
- **Full candidate-set capture recording and `caduceus review
  captures` (#1169).** Additive schema-v1 capture fields —
  `repository`, `config_posture_sha256`, and the full finder candidate
  set including dropped and refuted rows — are queryable locally with
  `caduceus review captures [filters...] [--json]`; the filter flags
  are documented in [docs/cli.md](docs/cli.md).
- **`review.max_changed_files` (default 300, range 1..=1000)
  (#1151).** The prep non-deleted changed-file cap is
  operator-configurable in both the in-process and OCI modes; the raw
  changed-file listing remains capped at 1000.

### Changed

- **Long-lived loop error bound is wall-clock (#801).** The loop's
  continuous-failure bound is a 60-minute wall-clock streak (any
  successful tick resets it) instead of a tick count; GitHub secondary
  rate limits surface as typed `RateLimited` and pace through the
  cadence gate instead of burning the error budget, and `GitHubApi`
  401 exits immediately (404s are handled per-repo under the 60-minute
  error window).
- **Finder token efficiency (#745, #746, #747, #748).** Tool results
  are shaped to final form at first append and never rewritten, so
  each round extends the previous request prefix; the
  retained-verbatim plateau halves to 80 KiB per lane with
  bucket-scaled retention keys (5/8/10/12) and dieted bodies cap at
  256 B; large-diff primes keep full diff sections only to a 256 KiB
  budget (later files are stubbed with read tools as the depth path);
  and a shared 64 MiB blob cache makes repeat and cross-lane reads of
  one path cost a single git subprocess pair per run.
- **`gh auth token` is deprecated.** Resolving the GitHub token
  through `gh auth token` logs a load-time deprecation warning naming
  the migration (GitHub App config or `CADUCEUS_GITHUB_TOKEN`);
  App-configured and env paths are unaffected.
- **Capture records (per-run LLM diagnostics) carry `usd_unavailable_n`**
  under schema version `1` (the 3.0 reset); pre-3.0 captures are not
  carried forward.
- **Test-only seams are gated behind the `test-seams` Cargo feature.**
  `*_for_tests`, `Services::for_tests`, and `with_jitter_seed` compile
  only for the test suite and are excluded from shipped release
  binaries (#1090).
- **Static secret rules allowlist test/fixture paths (#1170) and
  finder prompts suppress cosmetic noise (#1174).** Security static
  rules record hits under test, fixture, mock, stub, fake, spec,
  example, testdata, and database factory/seeder paths as structured
  `test_fixture_secret_allowlisted` drops instead of findings, and the
  finder prompts tighten style and cosmetic noise filtering.

### Fixed

- **Pool drain waits for in-flight runs (#878).** Drain previously
  returned while reviews were still running; it now completes only
  when every admission finishes, logs timed-out permits at the
  deadline, and second-signal escalation survives the listener future
  being dropped.
- **A watched repo answering 404 no longer exits the daemon (#833).**
  A renamed, deleted, or transiently 404 slug records a poll
  diagnostic for that repo and the tick continues serving the
  remaining repos; any other escaping 404 warn-and-continues under the
  60-minute error window.
- **OCI runs render USD spend like in-process runs.** The host ceiling
  and rate cards ride the worker budgets wire, so both engine paths
  enforce and report the same spend.
- **OCI startup recovery no longer kills still-running loop runs.**
  Reconciliation runs once per loop instead of every iteration, and
  the disk-pressure guard re-mints its watchdog token on recovery so
  post-recovery runs are not born cancelled.
- **`run --loop` no longer crash-loops on transient tick failures.**
  Transient errors warn and retry in-process; deterministic local
  errors (corrupt state, bad config) still exit immediately, and a
  persistent 60-minute failure streak exits non-zero.
- **Fast-merged PRs no longer lose their review to the CI gate.**
  Pending or absent CI admits immediately — only heads already known
  red are held back — and a recorded CI rejection is re-checked on
  later polls and clears automatically once CI is green, so a re-run
  head is admitted without a new push.
- **Log rotation is robust (#470, #472, #474).** `log_max_bytes`
  values below the 4096-byte floor are rejected at load; records are
  never split across the live/archive boundary; a failed rotation
  emits an in-log WARN and keeps retrying instead of latching off;
  and while rotation keeps failing, records past twice the budget are
  dropped and counted instead of growing the log without bound.
- **SQLite parity and fail-closed state decoding (#1080, #1081,
  #1092).** SQLite now matches the JSON backend across the reaper,
  `status`, `MetaStore`, and `migrate-state`; migration shortfalls,
  unknown lease states, and malformed OCI run rows fail closed
  instead of degrading to a default; circuit-store writes and lease
  transitions are atomic.
- **Review engine USD caps, salvage, and LLM client hardening
  (#1087).** USD ceilings are enforced across every stage (per lane
  and through the shared pool), a run stopped at a wall keeps the
  findings it already salvaged, HTTP 400 ladder downgrades fire only
  on format-rejection bodies, and non-streaming tool-call merges
  require a matching non-empty `id` and `name`.
- **GitHub API, check-lane, and daemon reliability (#1075, #1077,
  #1079, #1084, #1085, #1086).** Check runs are deduped to the latest
  attempt per publishing App, predecessor supersedes are capped, and
  pagination enforces same-origin `Link` targets with
  `x-ratelimit-remaining: 0` handling; static-PAT sticky adoption is
  scoped to the authenticated login with bounded marker pages; App
  auth token caching and check-lane FSM transitions are hardened; and
  the fork-quarantine sweep aborts on a snapshot error while finish
  errors propagate.
- **USD lane clamp removal and OCI token ceiling forwarding (#1180).**
  The launch-time max-rate USD lane clamp is removed — under
  `usd_ceiling` it could trip token-budget exhaustion prematurely —
  and a custom `review.token_ceiling` is forwarded into OCI workers.
- **State, daemon, and CLI reliability hardening (#1145, #1148).**
  Live state.db vacuum rebuilds hold `scheduler.lock` (#1128), failed
  review ticks report failures instead of IdleEmpty (#1133), terminal
  review state commits before fork-quarantine teardown (#1135), and
  `caduceus doctor --config-check` runs the full config validation
  directly (#1132).

### Security

- **Review workers never receive GitHub credentials.** The daemon
  reads `CADUCEUS_LLM_*` itself, the worker environment is a pinned
  `CADUCEUS_*` set with denied-name rules blocking token-shaped
  variables, and in OCI mode the tool-result redaction secret stays
  host-side.
- **Credential files moved out of the shared temp dir (#786, #834).**
  The per-invocation GitHub token file and credential-helper script
  live in `<state_dir>/cred-tmp/` (mode 0700 at both levels, removed
  with the invocation), and stale directories left by a killed
  predecessor are reaped.
- **Status output neutralizes control characters (#884).** Both human
  `caduceus status` renderers replace C0/C1 controls (including ANSI
  escape sequences), line/paragraph separators, and bidi/format
  controls in state-derived text with `?`, so PR-controlled strings
  cannot inject terminal sequences or spoof rows; JSON output keeps
  raw values.
- **Git subprocess and worktree containment hardening (#1078, #1082,
  #1093).** `GitRunner` runs git under `env_clear()` with a narrow
  preserved-variable set, every ref and SHA is validated before it
  reaches a git subprocess across the mirror entry points, option
  parsing is terminated with `--` (`--end-of-options` where `--`
  would start a pathspec), and `worktree::remove` requires the target
  to canonicalise to a strict child of an explicit caller-owned base.
  Review claim and reaper file operations refuse symlinks and
  non-directory entries.
- **Unified redaction and worker key scrubbing (#1083).** The logging
  and error redactors are one implementation covering more credential
  names, JSON-shaped assignments, bare token shapes, and URL
  userinfo, and the OCI worker LLM key is registered for scrubbing
  even when it differs from the host key.
- **URL, egress, and config-bound checks hardened (#1082, #1088).**
  `api_base` rejects userinfo and recognises loopback by parsed IP
  instead of a `127.` hostname prefix; registry override and fetch
  URLs pass the gateway base-URL validator (HTTPS, or HTTP on a
  loopback/private/LAN host; no userinfo); the `doctor` diagnostic
  canary runs with no network and inherits no host environment; and
  pre-3.0 config validation and worktree-GC day bounds fail closed
  instead of wrapping or ignoring values.
- **PEM redaction panic fix and fork, worktree, and scrubber hardening
  (#1147, #1148, #1172).** The PEM marker end search is anchored so a
  single-line PEM string can no longer panic the redactor (#1172),
  rerun-triggered fork PRs are routed through quarantine (#1129), fork
  SHAs are hex-validated before `git fetch` (#1130), review-worktree
  GC is contained to the review root (#1134), and remaining
  secret-path and log-scrubber gaps are closed (#1131).

### Known Limitations

- **Clean-slate one-way upgrade and rollback envelope.** Rollback
  restores the prior binary, prior config, and full pre-upgrade
  `state_dir` backup together; in-place downgrade of a live 3.0
  schema-v1 store is not supported.
- **Bounded graceful shutdown.** Drain waits `drain_timeout_seconds`;
  in-flight permits still active at the deadline are logged as timed
  out.
- **Initial packaged builds are x86_64 / amd64 only** (aarch64
  deferred post-3.0).
- **The eval/calibration seed corpus is synthetic-only at the 3.0 cut**
  (real=0, synthetic=49; real GT2 labelling tracked post-3.0 in #826).

## [2.3.0] - 2026-12-13

### Added

- **`caduceus review reset|reprocess|remove`.** Terminal review recovery
  matches the issue-queue lifecycle on both JSON and SQLite backends:
  same-generation reset (publication preserved), generation-bumping
  reprocess (publication re-armed atomically), and remove (queue entry
  + `ReviewState` dropped; history retained). Dry-run is lockless;
  live reset/remove take `daemon.lock`; active claim files are never
  relaxable. Bare `caduceus review` and `caduceus queue` now default
  to list. Closes #465.

### Changed

- **Review CLI envelope is `review/1.1`.** `review list` folds the
  former `status` phase counts into the human header and the JSON
  `counts` payload; mutation outcomes join the envelope family.

### Removed

- **`caduceus review status`.** Aggregate counts live on `review` /
  `review list` (optional `owner/repo` filter on `list` preserves
  the old status scoping). Scripts that called `review status` should
  switch to `review list` / `review list OWNER/REPO`.

### Fixed

- **`hermes caduceus logs --follow` survives `processor.log`
  rotation.** Follow reopens the live path when its inode diverges
  from the held fd after a rename-based size rotate, so streaming no
  longer freezes on the archived inode. Closes #469.
- **`processor.log` rotates and idle review-skip noise dropped to
  DEBUG.** The file layer now size-rotates the live log (default
  10 MiB, 5 numbered archives; `log_max_bytes: 0` or
  `log_keep_files: 0` restores unbounded append) without truncating
  an existing file on upgrade. Per-PR discovery skip events emit at
  `DEBUG`; the per-tick `review discovery complete` stats line remains
  the INFO aggregate. Opening the log deletes archives numbered above
  `log_keep_files` (capped at 1024). Closes #454.
- **HTTP conditional cache is bounded.** `<state_dir>/cache/http.json`
  caps at 512 entries / 32 MiB with LRU eviction; puts coalesce until
  flush (tick end + Drop); oversized legacy caches self-heal on open
  without operator action. Conditional GET / 304 reuse is unchanged.
  Closes #453.
- **`oci-runs/` no longer accumulates forever.** The tick's retention
  pass now prunes `<state_dir>/oci-runs/<run_id>/` directories older
  than `run_retention_days` (same window as `runs/` transcripts and
  state-dir backups), with a 1-hour freshness floor and a
  non-terminal-row guard so in-flight runs are never touched. A
  dispatch that aborts before the container starts also removes the
  just-created run dir. Closes #452.

### Security

- **`serde_json` bumped to 1.0.157** for RUSTSEC-2026-0650 / 0649 /
  0659.

## [2.2.0] - 2026-12-06

### Added

- **Cancel-on-merge for Auto Review (default on).**
  `auto_review.cancel_if_merged` (default `true`) cancels reviews when
  the PR merges after admission — pre-dispatch quiet skip, in-flight
  run-scoped watcher, and finalize that skips sticky publish with
  `review_skipped_pr_merged`. Set `cancel_if_merged: false` to restore
  dispatch-run-and-publish-on-merge. See `docs/auto-review.md`.

### Fixed

- **PRs-disabled (or gone) watched repos no longer spam per-tick WARNs.**
  A pulls-list `404` is classified with a one-shot repo GET, persisted
  under an isolated circuit scope, and skipped until the existing
  `circuit_open_interval_seconds` re-probe. Discovery and the rerun
  listener share one PR list per slug per tick. Transient failures
  still retry. Closes #455.
- **Merge-watcher Accept header and poll-failure warnings.** The
  in-flight merge watcher sends a correct Accept header and warns on
  the first transport/API failure plus every tenth consecutive failure
  after that (fail-open otherwise).

### Changed

- **Project home and published worker image are `jrpbuilds`.** Install
  paths, docs, and the release workflow use `jrpbuilds/caduceus`. New
  version tags publish `ghcr.io/jrpbuilds/caduceus-worker-reference`
  (`X.Y.Z` and `latest`). Digests already published stay on their
  existing registry path. The README version badge follows the latest
  GitHub release.

### Security

- **Vulnerability reports go to `jrp.builds@proton.me`** with "Caduceus"
  in the subject line. See `SECURITY.md`.
- **RustSec lockfile bumps** for transitive advisories: `h2` 0.4.21
  (RUSTSEC-2026-0258), `webpki-roots` 1.0.12 / `rustls-webpki` 0.103.17
  (RUSTSEC-2026-0381 / 0382), `url` 2.5.9 (RUSTSEC-2026-0592),
  `tokio` 1.54.1 (RUSTSEC-2026-0386), `rustix` 1.1.6
  (RUSTSEC-2026-0486).
- **`rusqlite` bumped to 0.43** for RUSTSEC-2026-0459 /
  CVE-2026-119375 (SQLite WAL page-cache disclosure).
- **Dependabot version updates** and a `cargo-audit` CI job added so
  future RustSec findings are caught in-repo.

## [2.1.0] - 2026-12-01

### Added

- **`migrate-state --to-sqlite` imports Auto Review sidecars.** The four
  JSON review files (`review_queue`, `review_state`, `review_history`,
  `review_ci_rejections`) load into empty SQLite tables with CLI row
  counts. Non-empty review tables are skipped so leftover JSON cannot
  overwrite newer SQLite rows. Docs cover the switch and rollback.

### Fixed

- **Operator-visible investigation-removal strings** say `v2.0.0
  (#331)` instead of `N+1`, matching the release notes.
- **`uv sync` installs the test group by default** so pytest matches
  the documented bootstrap without `--group test`.
- **Test-suite hygiene.** Doctor OCI identity probes are hermetic, the
  bridge signal-forward test uses a unique pidfile, the release canary
  surfaces cargo build failures, and OCI executor fast-path tests
  inject a missing engine binary so readiness refuses before any real
  `docker info` call.

### Changed

- **AGENTS.md rewritten** as a minimal contributor guide: `scripts/` is
  allowed, the gate uses nextest, and local-build rules document
  `TMPDIR` plus a shared target directory.
- **Hygiene:** removed a tracked build artifact, dead helpers, and
  status phase-count duplication; internal plan vocabulary was purged
  from `src/` and `tests/` comments.

## [2.0.0] - 2026-11-29

First published GitHub release. Version 1.0.0 was finalized in-tree on
2026-08-08 but never tagged or published; this cut is the first
artifact operators can download.

### Breaking

- **Investigation removed.** The `autofix-investigate` trigger label,
  the `ticket_label_investigation` config key, the investigation worker
  prompt, and the investigation finalization route are gone. A config
  that still carries `ticket_label_investigation` fails load (`unknown
  field`). On first store open, startup reconcile terminates and
  archives non-terminal investigation rows (nothing is silently
  dropped). See [docs/migration.md](docs/migration.md).
- **SQLite schema 10.** Stores written by this release (including the
  Auto Review CI-rejection table) will not open on an older binary.
- **Host networking removed from the OCI sandbox.** `sandbox.network`
  accepts `none` (default, loopback only) or `unrestricted` (the
  engine's isolated bridge). Host networking is structurally
  unrepresentable. Migration: use `none` unless you explicitly need
  bridge networking.
- **Bare `caduceus` prints help and does not tick.** A no-argument
  invocation used to rewrite to `caduceus run`; it now prints clap help
  and exits 0. Schedulers must call `caduceus run` explicitly. Closes
  #415.
- **`sandbox.reserved_host_disk_mb: 0` now disables the host
  disk-pressure watchdog** (previously rejected as invalid). Any
  positive value is the free-space floor in MB (default `2048`). Closes
  #245.

### Added

- **Auto Review CI gate (default on).** New
  `auto_review.require_ci_pass` (default `true`) admits a PR head only
  when combined commit statuses + check runs are green, or when no CI
  is reported at all. A failing head is recorded durably and later
  polls skip it without another CI call. Set `require_ci_pass: false`
  to restore fire-on-push. Closes #435.
- **Status surfaces review pipeline activity (#433).** `caduceus status`
  / `status --json` schema `7.8.0` adds zero-filled `review_phases`,
  read from the configured review backend without opening the store;
  human output lists `review phases:` and annotates tick-in-flight
  when live workers outlast the last completed tick. A corrupt review
  queue is noted without failing issue status.
- **`--json` on wrapper doctor and binary `queue reprocess` (#417).**
  `hermes caduceus doctor --json` emits a machine-readable report whose
  top-level `severity` mirrors the human 0/1/2 exit codes exactly;
  `caduceus queue reprocess --json` joins reset/remove/show on the
  versioned `queue/1.0` envelope. Setup help on both surfaces
  cross-references the two meanings of `setup`.
- **`hermes caduceus logs` surfaces the daemon log, run transcripts,
  and the doctor report (#416).** A new wrapper subcommand reads the
  diagnostic files the daemon already writes: `processor.log` (last 50
  lines by default, `--follow` streams, `--tail N` overrides),
  `runs/<run_id>.log` (`--run <RUN_ID>`), and `doctor.json`
  (`--doctor`). Missing targets print a clear diagnostic;
  credential-shaped lines are redacted; `--json` emits a
  machine-readable envelope.
- **Shared CLI display policy for `status`, `queue`, and `review`
  (#412, #413).** One gate (TTY && `TERM != dumb` && `NO_COLOR` absent)
  decides between the plain rendering and an interactive one: Unicode
  glyphs, aligned table columns, and width-aware wrapping. Piped, CI,
  `NO_COLOR`, and `TERM=dumb` output is byte-identical to before — zero
  ANSI bytes, tab separators intact — so grep labels and every `--json`
  envelope are unchanged. `hermes caduceus doctor` renders the same
  display layer and adds a tick-freshness check (WARN past 5 minutes,
  FAIL past 30) to the chained binary doctor (#414).
- **Per-generation comment publication (#394).** New
  `auto_review.publication_mode` (`update` (default) | `new_comment`)
  chooses how re-reviews reach the PR: `update` keeps PATCHing the
  single sticky comment (with the #393 banner); `new_comment` publishes
  a fresh comment per review generation and never edits history.
  Markers are generation-tagged so crash-heal and marker adoption stay
  exactly-once per generation in both modes.
- **Fork trust policy + quarantine fetch (#337).**
  `auto_review.fork_policy.allow_fork_prs` (per-repo opt-in list,
  default empty → fail-closed) lets opted-in repos review fork PRs
  through a per-PR quarantine clone: cloned from the trusted base URL,
  SHA-anchored fetch from the fork URL, merge base computed inside, and
  removed at terminal status or by a per-tick orphan sweep. Fork PRs
  (and PRs whose head repository cannot be identified) are skipped with
  a structured event when not opted in.
- **Review observability CLI (#318).** `caduceus review status
  [<owner/repo>] | list | show <owner/repo> <pr> [--json]` reads the
  review stores on both state backends with a versioned `review/1.0`
  JSON envelope; `show` parses history documents defensively (older
  schema versions surface raw with a `parse_error`, never
  back-migrated), and each entry's verdict is derived from its latest
  same-generation history row. `review list` shows each entry's own
  verdict, so superseded SHA entries render their historical result
  (#387).
- **Review result validation and mutation enforcement (#305, #306).**
  The review worker's result document is fully validated (`review`
  present iff `status` is `success`; `verdict` must be `fail` iff a
  finding is blocking; finding paths must be repo-relative, 1-based
  lines require a path), and a worker that modifies tracked files or
  daemon control files fails terminally with a recovery hint pointing
  at the preserved worktree, without burning the retry budget.
- **Review worker prompt and OCI review sandbox profile (#303).** The
  review worker prompt is sectioned and trust-separated in a fixed
  order (daemon policy and output schema trusted first; PR metadata,
  diff, repository context, and discussion untrusted and
  fence-escaped) with deterministic per-section byte budgets; a diff
  over budget skips the run via a structured event instead of
  consuming the retry budget. The OCI sandbox host-path allow-list is
  target-aware: PR-review worktrees are admitted only under the
  review root.
- **Review persistence stores (#295).** The sibling review queue,
  per-`(repo, pr)` review state (with a monotonic generation guard),
  and append-only review history land on both state backends; the
  store envelope activates atomically (SQLite `SCHEMA_VERSION` 7→8,
  JSON envelope 1→2 with in-place upgrade), and a pre-2.0.0 binary
  hard-fails on review-era state. Same-SHA dedup is a read path
  (`last_reviewed_head_sha` + active-queue check). Concurrency and
  crash-recovery guarantees — single claim per review, container-kill
  recovery, no duplicate comments on restart, stale-generation
  suppression — are pinned by integration tests (#314).
- **Review worktree mode (#299).** Review worktrees are materialised
  as disposable, non-pushable detached-HEAD checkouts at the exact PR
  head SHA against the daemon-owned bare mirror, with a versioned
  metadata sidecar freezing the merge base; a reaper reclaims stale
  entries via `worktree-gc` / the tick.
- **Auto Review configuration block (#320).** New `auto_review:`
  config section (`enabled`, `draft_pull_requests`, both default
  `false`) opts a daemon into automatic PR review; enabling it requires
  `executor_mode: oci` with a valid `sandbox:` section. New top-level
  `max_reviews_per_tick` (default `worker_parallelism * 4`, `0` =
  unbounded) bounds per-tick review admission.
- **Queue inspection and removal CLI (#265).** `caduceus queue show
  [<owner/repo#n>] [--json]` lists every entry as a human table or
  full detail with a versioned `queue/1.0` JSON envelope; `caduceus
  queue remove <owner/repo#n> [--dry-run] [--force] [--json]` drops a
  queue entry entirely — refusing in-flight or done entries by
  default and an active claim file always. The `hermes caduceus`
  wrapper passes `queue`, `worktree-gc`, and `migrate-state` through
  to the binary.
- **Hardened per-run OCI baseline.** Non-weakenable for both engines:
  `--memory-swap` pinned equal to `--memory`, bounded engine logs,
  resolve-time denial of devices, engine/runtime socket mounts, and
  host namespace sharing, bounded diagnostic log capture under
  `<state_dir>/oci-runs/<run_id>/engine.log`, and resource floors so a
  zero tmpfs size cannot silently apply an engine default.
- **Host disk-pressure watchdog.** `sandbox.reserved_host_disk_mb` is
  consumed as a free-space floor sampled every 30 s across the
  filesystems hosting the state dir, repo storage, and OCI output
  dirs. On breach, in-flight OCI work is terminated and new OCI
  dispatch is refused until the reserve recovers (256 MiB hysteresis).
- **CLI reference page (#264).** `docs/cli.md` documents every
  `caduceus` subcommand and flag, exit codes, JSON envelope versions,
  locking and refusal semantics, and the `hermes caduceus` wrapper
  surface.
- **Auto Review documentation (#325).** User guide, config reference,
  migration guide, operator recovery cookbook, and release notes for
  Auto Review (PR-revision code review).

### Changed

- **README reframed around the two core jobs.** The README now leads
  with Caduceus's two flows — automated PR review (sticky PASS/FAIL
  verdicts, `/caduceus review` re-review) and handoff-ticket
  implementation — instead of framing the project as "labeled issue →
  PR" with review as an afterthought. The ~400 lines of OCI
  implementation minutiae and the duplicated replacement-install manual
  were cut; the README now points at the migration guide and
  certification doc instead.
- **Bare `hermes caduceus` shows help (#411).** Invoking `hermes
  caduceus` with no subcommand now prints the full help to stdout and
  exits 0 (git-style) instead of failing with an argparse error.
- **Readable `/caduceus-status` chat output (#410).** The slash command
  now renders a verdict line, tick times as local wall clock plus
  relative age instead of nanosecond ISO strings, decoded tick
  outcomes, a compact table of non-zero phases, and omits unknown
  rate-limit lines. `caduceus status --json` and the wrapper CLI are
  untouched.
- **Configurable git author identity (#210).** `git_author_name` and
  `git_author_email` now resolve per field through explicit config,
  host git config, and a fallback identity.

### Fixed

- **Re-review updates are visible on the PR (#393).** The sticky review
  comment is edited in place, which made a re-review easy to miss.
  Every re-publication (review generation > 1) now prepends an
  `> [!IMPORTANT]` banner naming the reviewed short SHA and the
  generation; the first publication keeps the current body.
- **Finished-run artifacts are now retained, not kept forever
  (#403).** `<state_dir>/runs/` had no retention at all. The same
  `run_retention_days` window (default 30 days) that sweeps state-dir
  backups now also prunes finished-run artifacts, with a
  heartbeat-freshness guard so the sweep cannot delete an in-flight
  run's heartbeat and let GC reap a live worktree.
- **`run_retention_days` now actually prunes state backups (#402).**
  The documented config knob had zero consumers since the crate
  scaffold. The tick now sweeps the state dir's timestamped backup and
  corruption archives older than the window (default 30 days), and the
  cutoff math is saturating so a huge window can no longer panic the
  tick.
- **`hermes caduceus` now exposes the binary's full command set
  (#389).** The wrapper registers `run` and `review` REMAINDER
  passthroughs (previously argparse `invalid choice` errors), with a
  dedicated subprocess bound for `run` long enough to supervise
  workers. A drift-guard test asserts the wrapper's subcommand tree
  covers the binary's exactly.
- **Finalize-path GETs no longer fail on a benign 304 (#385, #396).**
  The ETag-cached GitHub client answers an unchanged URL with HTTP 304
  plus the cached body; nine status checks treated any non-200 as a
  failure, so a finalize retry on an unchanged PR failed permanently
  (the merge-status poll retried with exponential backoff forever and
  the sticky comment never appeared). All now parse the cached body
  exactly like a 200.
- **Successful ticks project the real next-allowed-poll time.** The
  tick's success path recorded `next_allowed_poll_at` with a
  hard-coded interval of 0, so after every successful tick
  `caduceus status` showed a "next allowed poll" in the past. The
  configured `poll_interval_seconds` is now threaded through.
  Display-only: the gate itself reads `last_tick_finished`.
- **Cadence-skipped ticks no longer slide the poll gate (#384).** A
  tick skipped by the cadence gate recorded its own timestamp as
  `last_tick_finished`, re-arming the window from the skip: with the
  default `poll_interval_seconds: 120` and a 2-minute cron, every
  invocation landed inside the freshly-slid window and skipped again —
  a silent, permanent poll loop. A skipped outcome now records only
  its outcome; the gate measures from the last completed tick.
- **Completion-gated discovery dedup for Auto Review (#333).** The
  daemon now persists `ReviewState.last_reviewed_head_sha` when a
  review completes, not only at publication finalization. Previously
  the finalizer ran before the drain completed the review, so the next
  tick re-admitted the identical head SHA and the worker re-ran the
  same SHA every tick with no sticky comment ever published.
- **`caduceus run` now initialises file logging (#386).** The CLI `run`
  handler — the entry path the cron wrapper actually takes — never
  called the logging initialiser, so `<state_dir>/processor.log` was
  never created and the structured log stream was silently dropped.
  The handler now initialises logging right after config resolution
  and flushes before exit.
- **Status commands in non-Hermes shells (#263).** `hermes caduceus
  status` (and every adapter subcommand shelling out to the daemon
  binary) no longer fails with `no configuration source found` in
  shells that do not export `HERMES_HOME`; explicit overrides are
  preserved.
- **Live OCI certification suite fixes (#252).** The shared live-test
  fixture applies the configured reference image to every test (CI legs
  no longer run most of the adversarial suite against alpine), and
  container exit codes are read back authoritatively for OOM /
  cancellation / timeout assertions.
- **Test-suite hygiene.** The release canary no longer rewrites git
  identity into the developer clone; E2E fixtures reap orphaned
  `git daemon` processes from interrupted runs (#383) and pre-flight
  executable scripts against the transient `Text file busy` error; and
  the doctor JSON-path test is hermetic on CI runners without `hermes`
  on `PATH` (#417).

### Security

- **rustls bumped to 0.23.46** (GHSA-h2v8-394m-p7vv,
  GHSA-w44r-93j7-qv28, GHSA-c8m5-c952-6cm4, GHSA-vp88-798v-h67f).
  Lockfile-only transitive bump via `reqwest`'s `rustls-tls` feature.
- **rustls 0.23.45** addressed the TLS 1.3 record-alignment advisory
  for the 0.23.13–0.23.44 range.
- **Fork trust posture documented** in
  [docs/security/fork-trust-posture.md](docs/security/fork-trust-posture.md)
  covering containment, credential paths, and private-fork opt-in.

## [1.0.0] - 2026-08-08

### Added

- **Scheduler leadership.** A single leader is elected per host with
  TTL-based leases. Followers defer to the leader's tick, eliminating
  the dual-tick race that v0.1.0 silently tolerated.
- **Bounded concurrency.** Up to N workers run in flight at once per
  cron tick, and a single repository never runs two workers
  concurrently. Replaces the host-wide tick lock. Closes #107. Closes
  #109.
- **Circuit breakers.** Per-destination breakers trip after consecutive
  failures and cool down on a configured schedule, bounding the blast
  radius of an upstream outage.
- **Daemon-owned repositories.** Repositories live in the daemon's state
  directory, not in the operator's working tree. Workers fork isolated
  worktrees on demand, replacing the v0.1.0 "work in the operator's
  checkout" model.
- **Incremental GitHub discovery.** Discovery scans the known repository
  set first and only falls back to a full list when needed. Per-repo
  ETag caching reduces unauthenticated API calls.
- **Finalization checkpoints.** The reconciler persists a checkpoint
  before each external side effect (push, comment, close,
  merge-detect) and resumes from the last checkpoint on restart. A
  crash mid-PR no longer re-runs the side effect.
- **Reconciler for ambiguous side effects.** When the daemon restarts
  mid-PR, it queries GitHub for the current state and only re-runs the
  side effects that didn't land.
- **SQLite state backend switch.** `migrate-state --to-sqlite` imports
  the JSON queue into the SQLite store and flips `state_backend` to
  `sqlite` in the operator's config. Closes #110.
- **Human-review lifecycle.** Pull requests can be placed in a
  human-review-required state that pauses auto-merge and records the
  operator's review decision.
- **OCI executor.** A trait-shaped executor seam with an OCI-backed
  implementation handling mount configuration, secrets, network
  policy, and lifecycle. Replaces the v0.1.0 in-process command
  runner.
- **Isolation policy enforcement.** The executor enforces a read-only
  root filesystem, an explicit secret allowlist, a deny-by-default
  network policy, and a baseline image.
- **Production configuration bootstrap.** `caduceus setup` generates a
  non-secret configuration with a deterministic token resolution chain.
- **Worker deadlines.** A configurable timeout kills the worker process
  tree (including orphaned grandchildren) via SIGTERM → SIGKILL with a
  grace window. Replaces the v0.1.0 "wait forever" model.
- **Worker transcripts.** Worker stdout and stderr are persisted to a
  bounded, rotated transcript file and surfaced in status output.
- **Hardened Git invocation.** Every `git` subprocess runs through a
  `GitRunner` that validates arguments, applies a timeout, and captures
  exit codes correctly so signaled kills aren't silently reported as
  success.
- **Integration test suite.** Ten canonical end-to-end scenarios cover
  the four cases v0.1.0 explicitly excluded: happy path, partial PR
  retry, grandchild timeout, and concurrent worker execution.
- **Cross-subsystem failure matrix.** A 70-case matrix pairing each
  subsystem's failure mode with the daemon's observable behaviour.
- **Release-binary canary.** The full test suite runs against the
  release artifact, not just the debug build.
- **Operator documentation** for architecture, configuration,
  installation, plugin lifecycle, CI, and Hermes integration.
- **Per-tick claim cap.** `max_issues_per_tick` bounds how many queue
  entries a single tick will claim before returning, so wall-clock per
  tick is predictable. Default `worker_parallelism * 4`; `0` opts into
  the unbounded drain-the-queue behavior. Closes #108.

### Changed

- **Source tree restructured.** The flat `src/` from v0.1.0 is now
  organised by subsystem, with eight oversized modules split by
  responsibility.
- **Doctor output rewritten.** `hermes caduceus doctor` now groups
  findings by severity and surfaces the actual fix, not a category
  code.
- **Tests reorganised.** Tests live in `tests/<subsystem>/` subfolders
  with a topic-based naming scheme.

### Fixed

- **Dual-writer transcript race.** The daemon no longer opens the run
  transcript; the supervisor is the sole writer of
  `<state-dir>/runs/<run-id>.log`. Previously the daemon re-opened the
  same path with truncate, silently clobbering worker bytes written
  before its open. Closes #134.
- **Supervisor stdout capture.** The supervisor now pipes worker stdout
  into the bounded transcript alongside stderr instead of discarding
  it. Closes #126.
- **Supervisor cancel/DONE race.** The protocol loop drains the
  worker's `DONE` frame before firing the cleanup cancel, so a worker
  that exits 0 cleanly is no longer reported as cancelled. Closes #130.
- **Supervisor hidden-command dispatch.** The hidden
  `__worker-supervisor` token is now matched only as the first argument
  after the binary name, so a copy-pasted debugging recipe can no
  longer drop a normal CLI invocation into supervisor mode. Closes
  #129.
- **Status exit codes.** Every status call now exits with the
  documented code instead of always returning 0.
- **GitHub auth token resolution.** The daemon now resolves the GitHub
  token through the full chain (config → env → `gh auth token`) and
  degrades gracefully when absent instead of panicking.
- **Cron dispatcher wiring.** The Python plugin calls the hermes-cron
  CLI subprocess and parses the JSON response, replacing the path that
  silently lost dispatch on Hermes upgrades.
- **Worker environment injection.** The supervisor injects the required
  `CADUCEUS_*` env vars into the worker subprocess so state and config
  resolve consistently.
- **Worktree lock cleanup.** The daemon removes the empty
  `.worktrees/.lock` file on every exit path — normal, panic, or
  SIGKILL. Operators no longer need to manually `rm` the lock file
  between failed dispatches.
- **Investigation finalization checkpoint.** The investigation
  finalization path now persists durable checkpoints around the
  findings comment; a crash after the comment no longer re-dispatches
  the worker and posts a duplicate. Closes #120.
- **Code-ticket pre-PR queue checkpoints.** The code finalization path
  now persists a durable checkpoint at each stage (validated /
  committed / pushed / PR created); a crash after a commit or push
  resumes at the recorded stage instead of creating a duplicate
  branch/commit. Closes #119.
- **Supervisor ACK gate.** The supervisor spawns the worker only after
  the daemon ACKs the `READY(pgid)` frame, so no worker process exists
  before the PGID is confirmed. Closes #125.
- **Supervisor frame length validation.** The supervisor's stdin
  readers validate the frame length before allocating and use
  exact reads for the header, so a malformed or truncated header from
  a crashed/hostile worker is rejected without a multi-GB allocation.
  Closes #127. Closes #128.

### Security

- **Adversarial isolation tests.** Escape, leak, network, and
  cancellation tests verify the executor cannot reach the host system,
  leak secrets into the worker environment, or escape the network
  policy; the adversarial suite runs against the real executor, not a
  mock.
- **Network policy.** Outbound traffic from the executor is
  allowlist-only by default.
- **Mount and secret allowlist.** The executor refuses to mount
  non-allowlisted paths or load secrets outside the explicit allowlist.

### Known Limitations

- **Environment-dependent integration tests.** A handful of tests expect
  the `caduceus` binary on the default `PATH` and a healthy `doctor`
  run. CI runs them in a controlled environment; on a bare host, put
  the binary on `PATH` first.
- **Linux is tier-1.** macOS builds and runs, but is not exercised in CI
  before a release. Windows is not supported.

## [0.1.0] - 2026-07-15

Initial public release. Supports a single host and worker, PAT
authentication, JSON state, dry runs, investigation tickets, and Hermes Agent.

### Added

- Rust daemon, Python reference bridge, and Hermes plugin.
- Dry-run and investigation-ticket workflows.
- Migration with `caduceus migrate-state` and corruption recovery with
  `caduceus recover-state`.
- Worker supervision, claim and heartbeat handling, and a nonblocking
  whole-tick lock.
- An operator migration guide (later superseded by the recovery guide).

### Known Limitations

- One issue is processed per host-wide tick; a slow worker blocks later
  work.
- Authentication uses a personal access token only.
- State is JSON, written atomically with `temp + fsync + rename`.
- `caduceus status` exit codes were not mapped to the CLI contract;
  every status call exited 0 regardless of outcome.
- The release did not include runtime tests for code and investigation
  success, partial PR-response retry, timeout with a grandchild, or
  concurrent worker execution.

### Security

- Did not publish a security contact or disclosure policy.

[Unreleased]: https://github.com/jrpbuilds/caduceus/compare/v3.0.0...HEAD
[3.0.0]: https://github.com/jrpbuilds/caduceus/releases/tag/v3.0.0
[2.3.0]: https://github.com/jrpbuilds/caduceus/releases/tag/v2.3.0
[2.2.0]: https://github.com/jrpbuilds/caduceus/releases/tag/v2.2.0
[2.1.0]: https://github.com/jrpbuilds/caduceus/releases/tag/v2.1.0
[2.0.0]: https://github.com/jrpbuilds/caduceus/releases/tag/v2.0.0
<!-- 1.0.0 was finalized in-tree on 2026-08-08 and never published as a Git tag. -->
[1.0.0]: https://github.com/jrpbuilds/caduceus/blob/main/CHANGELOG.md#100---2026-08-08
[0.1.0]: https://github.com/jrpbuilds/caduceus/blob/main/CHANGELOG.md#010---2026-07-15
