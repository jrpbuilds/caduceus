# Changelog

All notable changes to Caduceus are documented here. The format is
based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning 2.0.0](https://semver.org/).

## [Unreleased]

### Added

- **Stale credential temp-dir reaping (#834).** `GitRunner`
  construction now best-effort reaps `<state_dir>/cred-tmp/`
  subdirectories left by a predecessor killed mid-invocation
  (SIGKILL/power loss prevented `CredentialFiles::drop` from
  running, leaving a live token file at rest): only ULID-named
  dirs older than 2× the git timeout + 60 s are removed, one
  `cred_tmp_reaped` log event fires when anything is reaped,
  and foreign entries (non-ULID names, files, symlinks) are
  never touched.
- **Status control-character neutralization (#884).** Both
  human `caduceus status` renderers now replace C0/C1 control
  characters (including ANSI/OSC escape sequences), Unicode
  line/paragraph separators, and bidi/format controls in
  state-derived text — last errors, diagnostics, blocked and
  worker fields, corrupt-state messages — with `?` before
  formatting, so queue/worker-controlled strings cannot inject
  terminal sequences, spoof lines, or reorder visible rows. JSON output keeps raw
  values (JSON escaping renders them inert). The interactive
  renderer's disk-classes label now matches the plain
  renderer's `disk classes (bytes):`.
- **Engine default flipped to `in_process` (§2.5 cutover).**
  Absent `auto_review.engine` now resolves to the in-process
  engine (was `oci`); explicit `engine: oci` remains
  permanently selectable as the rollback. Doctor advisories
  follow the resolved default, including naming a set
  `CADUCEUS_LLM_BASE_URL` gateway as the in-process egress.
- **models.dev registry pricing fallback (#823).** Gateways whose
  `/models` carries no pricing (LiteLLM proxy, direct
  OpenAI-compatible providers) now resolve stage-model rates
  from the public models.dev catalog: a keyless GET persisted
  to `<state_dir>/registry-pricing-cache.json` (0600,
  schema-versioned), refreshed at load/tick when older than
  7d. Precedence per model: config `usd_rates` override >
  fresh gateway fetch (≤24h) > registry (fetch age ≤7d;
  older treated absent) > stale gateway cache > unresolved —
  with `usd_ceiling` set, a stage model resolving from no
  source still refuses load naming the model (a hand-written
  override ahead of the registry is the explicit escape).
  Ids resolve by exact key/`canonical_model_id`, then
  vendor-scoped, then bare id only when every provider lists
  one price (conflicting prices are ambiguous = unresolved,
  never guessed); doctor's pricing-source rows show
  `registry (<age> ago)`.
- **OpenRouter-shaped pricing catalogs (#822).** The gateway
  pricing fetch also recognizes OpenRouter's decimal-string
  `pricing{prompt,completion,input_cache_read,...}` shape
  (exact ×10^15 conversion, never float; `"-1"` skips the
  entry, `"0"` is priced-free) and maps
  `pricing.overrides[]` `min_prompt_tokens` tiers onto rate
  cards: a tier applies when total prompt tokens are
  strictly greater than its threshold, the highest
  applicable tier wins, and unset legs inherit the base
  card. Time-window and unrecognized-condition overrides
  are skipped per the publisher's guidance. Doctor's
  pricing-source rows show the tiers.
- **L2 lab soak runner (B3, CAD-111).** `tests/eval/lab_soak_test.rs`
  runs the full review engine over the frozen SYN-L2 corpus in
  Arms A/B/C behind `CADUCEUS_LAB_SOAK_LIVE=1` (ignored by
  default, no spend in CI), emitting `l2-lab-soak-run/1` JSONL
  rows for the B4 aggregator. Embedder note: `LoopBudgets`
  gains the public `coverage_nudge_prototype` field (default
  `false` on every production path; only the lab runner's
  Arm C sets it) — exhaustive `LoopBudgets` literals must add
  the field or spread `..Default`/`..bucketed()` (crate is
  `publish = false`; in-tree callers updated).
- **Automatic USD rates sourcing from the gateway catalog.**
  With a USD ceiling set, the daemon fetches per-model
  standard-rate cards from the gateway's models catalog (same
  key, integer nano-USD legs) at loop start when the cache is
  missing or past 24h, persisting them to
  `<state_dir>/pricing-cache.json` (0600); a stage model that
  resolves from no source triggers one startup fetch at load,
  and tick refreshes apply to the running daemon's in-memory
  rates. Load-time resolution
  per model: config `usd_rates` override > fresh fetch > stale
  cache (still binds) > unresolved. A `null` required leg
  (`input`/`cached_input`/`output`) is unknown (entry skipped,
  never free; `cache_write` alone retains the entry, priced as
  input); explicit gateway `0` is priced-free.
  Ceiling set + unresolvable still refuses at load naming the
  model; ceiling unset loads with a loud warning, and
  `caduceus doctor` gains per-model USD pricing-source rows
  (override / fetched / stale / unresolved). Hand-written
  rates keep winning untouched.
- **Doctor warning when verifier resolves to the finder model
  (#779).** `doctor --config-check` now warns (in-process engine
  only) when the resolved verifier model equals the resolved
  finder model — set
  explicitly equal via `CADUCEUS_LLM_MODEL_VERIFIER`, or reached
  via the R04 fallback when the override is unset. Advisory
  only: resolution, fallback behaviour, and exit codes are
  unchanged (R04 extension, recorded in the spec decision log).
- **Capture schema v12: leg-weight stamp + L2-S5 prep facts.**
  Capture schema bumps to 12, the version this release writes:
  each record now echoes the leg-weight reporting stamp
  (`leg_weight_stage` + `leg_weight_stamp`, for paired-replay
  arm reconstruction) and the L2-S5 prep facts (raw changed
  and reviewable file counts, total churn, priority-set
  size, sampled flag, plus per-lane `examined_priority_count`;
  CAD-111). All fields are serde-defaulted and visibility
  only; historical captures are immutable.
- **`gh` credential rung deprecation warning (S3.2a).** Resolving
  a GitHub token through `gh auth token` now logs a load-time
  deprecation warning naming the migration (GitHub App config or
  `CADUCEUS_GITHUB_TOKEN`); the warning never carries credential
  material and fires only when resolution actually lands on the
  `gh` rung — App-configured and env paths are unaffected.
  No doctor surface (Phase 3 Steps ruling).
- **OCI worker-run entrypoint (slice 2/5).** `caduceus worker-run`
  runs the review engine in-process inside the sandbox container
  from a host-written input envelope (`CADUCEUS_INPUT_PATH`) and
  the slice-1 stanza env (`CADUCEUS_SANDBOX_MODEL` / `_BASE_URL` /
  `_VERIFIER_MODEL`, dedicated `CADUCEUS_WORKER_LLM_API_KEY`),
  writing the bound output envelope (`run_id` + `head_sha` echo)
  to `CADUCEUS_RESULT_PATH`. Fail-loud on any missing env var,
  envelope field, or model mismatch — never a silent default, and
  the host key never satisfies the worker slot. Per the slice-1
  C1 ruling (omit-and-disclose), the redaction secret stays
  host-side in OCI mode: tool-result redaction does not apply
  inside the container (see `docs/auto-review.md`). The RepoTools
  git argv surface was audited for the in-container exposure (C5)
  and pinned by tests.
- **Host OCI binary tail (slice 3/5, #712).** `engine: oci`
  with the binary-worker stanza (declared `sandbox.model` +
  dedicated worker key in `sandbox.pass_env`) now dispatches
  the `worker-run`
  image entrypoint over a read-only bare-mirror mount: the
  host serializes `prep-input.json` into the run output
  mount, and intakes the result envelope as untrusted
  input — 10 MiB pre-parse cap, strict duplicate-key
  rejection, `run_id`/`head_sha` run binding, inner-v3-only
  validation, capture-coherence bounds with pooled-spend
  recomputation, and host re-scrub before persist.
  Missing/hostile envelopes are typed execution failures,
  never empty publishes. The harness shape is unchanged
  when the stanza signal is absent. Builds on the #710
  stanza fields and #711 `worker-run` envelope.
- **POST 401 refresh-retry (S3.1b, #706).** App-authenticated
  POSTs now join the S3.1a retry-once lane: on 401 the cached
  installation token is invalidated and re-minted via the
  `bearer_after_rejection` seam and the identical body replays
  exactly once (a 401 refused the credential before the create
  was processed, so no duplicate create is possible). Non-401
  outcomes — 5xx, transport errors, timeouts — are never
  retried, a second 401 surfaces as an error, and the mint
  endpoint itself is never retried. PAT clients are unchanged.
- **Zero-Ok honest partial posting (L4 S5).** A review where no
  finder lane ran Ok and static analysis found nothing no
  longer refuses publication (`NoPublish`): it posts an
  explicit partial instead — findings empty (or only
  salvaged GateOff rows), the degraded aggregate naming every
  lane's failure class or skip reason, and the summary
  leading with the Incomplete prefix, so the run reads as a
  completed-but-degraded review rather than a hung bot.
  Scheduler-side, the nothing-reviewed shape now takes the
  publish route and then routes by its dominant lane class
  (circuit/requeue semantics preserved); the refusal arm is
  unreachable from the engine, and static-only and salvaged
  publishes keep their success route. Persisted-wire note:
  the `lane_failure` class taxonomy for `LlmApi` statuses is
  aligned with the scheduler (200, 3xx and
  400/402/403/404/413/422 move `worker` → `terminal`; 1xx
  and the remaining 4xx except 429 move `worker` →
  `infrastructure`; 401, 429 and 5xx unchanged) — capture
  schema stays 12 and historical captures are immutable. The WA-3
  deadline/ceiling literals are retained byte-exact as
  reserved strings, and `assemble_partial_capture` remains
  as a pinned capture shape with no engine producer.
- **Failed-lane capture salvage (L4 S4).** Candidates a finder
  lane already emitted no longer die with the lane: tool-loop
  error paths carry the lane's resolved captures and drops
  on the failure, and the merge salvages them into the
  published outcome flagged lane-unavailable — stamped
  through the L1 gate-off path, so salvaged findings publish
  provisional and are never verifier-confirmed, while the
  degraded note names the failed lane as before. The panic
  path still carries nothing (its accumulator unwinds with
  the lane); single-shot lanes have no resolved captures at
  their exits and are unchanged. No capture-schema change:
  salvaged rows ride the existing capture shapes with their
  `source_finder` stamp intact.
- **Finder pool drain-stop (L4 S3).** The shared per-review token
  pool now stops lanes, not just nudges them: once a lane's
  borrowable headroom (pool cap less pooled spend and the
  other undrained lanes' C-lite floors) reaches zero, the lane
  stops starting rounds and takes the forced-final path under
  the distinct `pool` break reason — never the lane-wall
  `tokens` label — so posted coverage provenance and
  calibration censoring attribute the stop to the pool. Pooled
  finder spend stays within the pool cap plus one in-flight
  and one forced-final response per lane; a lane's own floor
  remains spendable to the last token, and a sibling's exit
  (clean, drain, failure,
  deadline) re-opens headroom for lanes still running. Inert
  for ordinary converging reviews at every preset; under
  full contention at the recommended B0/B1 shape (cap equals
  the summed lane walls) the stop line sits at the cap less
  the other lanes' floors, so only hot pools bind; capture
  schema bumps to v10 (the `pool` break reason), superseded
  within this release by v12 (see the v12 entry above).
- **USD footer spend line in published reviews (#658).** When a
  `usd_ceiling` is set, the sticky comment footer now shows pooled
  judged spend against the ceiling at standard rates with the
  judged-source split (upstream/computed/estimated) named; the
  no-ceiling rendering is byte-identical and the missing-coverage
  note remains in the Degraded segment. Review meta persists the
  ceiling, pooled spend, and per-source splits (serde-defaulted, so
  pre-existing rows read back unchanged).
- **GC M6+L7: per-class byte ceilings, bounded log degradation (#663).**
  Retention sweeps enforce per-class byte ceilings
  (`run_artifact_bytes_ceiling` and `capture_bytes_ceiling` at 512 MiB,
  `oci_run_bytes_ceiling` and `attic_bytes_ceiling` at 2 GiB; `0`
  disables) after the age legs, oldest-first and never inside the
  1-hour freshness floor, with unmet overage reported in sweep
  outcomes and tick logs. `processor.log` writes stay bounded while
  rotation is failing — records beyond twice `log_max_bytes` are
  dropped and counted, recovery is marked in-log — instead of
  appending without bound. `doctor` reports per-class disk bytes and
  degraded log rotation; `caduceus status` schema bumps to 7.9.0
  (`doctor.disk_classes`, `doctor.processor_log_degraded`).
- **USD spend ceiling judged at standard rates (CAD-119).** New
  `auto_review.usd_ceiling` (dollars) bounds per-review estimated spend
  alongside the token ceiling, enforced at stage launch and before the
  verifier gate. Judged spend uses a fairness precedence — upstream
  undiscounted reported cost, then canonical token legs priced at
  operator-declared standard undiscounted rates (`auto_review.usd_rates`,
  nano-USD per Mtok per model, required while the ceiling is set), then
  labelled partial-legs and totals fallbacks, then $0 with a counted
  missing-coverage note; discounted/charged figures stay telemetry only.
  Capture schema bumps to v8 (usage legs and cost witnesses, synth
  outcome/attempts echoes, USD ceiling and pooled judged-spend echoes,
  the `review_run_id` claim stamp for GT2 joins, and the
  `degraded_reason` echo closing the CP4 P2 driver gap; v9 adds the
  pool-nudge row key below; v10 (finder pool drain-stop, above)
  is the version this release writes); v≤7 payloads
  read back unchanged via serde defaults. Tier 1 provider
  rows only (Experiential, OpenRouter, LiteLLM standard shape); see
  `docs/auto-review.md`.
- **DeepSeek direct USD provider row (Tier-2).** The OpenAI-compat base
  `https://api.deepseek.com` is now a documented Tier-2 row: cache-hit/miss
  input split via `prompt_tokens_details.cached_tokens`, reasoning inside
  completion, no cache-write leg — responses judge Estimated (exact
  quantities) at the declared off-peak standard card (peak 2× disclosed,
  not judged). Docs, wiremock fixtures, and this entry only; no `src/`
  change. Fixtures are synthetic shapes from DeepSeek's documented usage
  schema pending live capture with a maintainer key.
- **Z.ai (GLM) USD provider row (Tier-2).** The international GLM base
  `https://api.z.ai/api/paas/v4` is now a documented Tier-2 row: optional
  `cached_tokens` detail (intermittent), no reasoning count or cache-write
  leg — responses judge Estimated, exact when cached detail is present and
  at the input-rate superset when it is not; cached-input storage fees stay
  excluded from the judged card. Docs, wiremock fixtures, and this entry
  only; no `src/` change. Fixtures are synthetic shapes from Z.ai's
  documented schema pending live capture with a maintainer key.
- **Mistral (La Plateforme) USD provider row (Tier-2).** The
  OpenAI-compatible preview base `https://api.mistral.ai/openai/v1` is now
  a documented Tier-2 row: cached-token detail when the compat base
  returns it (prompt-inclusive subset), no reasoning count or cache-write
  leg — responses judge Estimated (exact with detail, input-rate
  superset on the bare-trio shape); `service_tier` is ignored and each
  configured endpoint variant declares its own standard card. Docs,
  wiremock fixtures, and this entry only; no `src/` change. Fixtures are
  synthetic shapes from Mistral's documented schema pending live capture
  on the compat base (preview drift = re-capture duty).
- **xAI (Grok) USD provider row (Tier-2).** The base
  `https://api.x.ai/v1` is now a documented Tier-2 row: cached-token
  detail inside prompt, reasoning reported disjoint or subset (core
  reconciliation against `total_tokens` decides), no cache-write leg —
  responses judge Estimated (exact quantities) at the declared card,
  with the ≥200000-token long-context tier (2×) declared per model;
  `cost_in_usd_ticks` stays unread telemetry. Docs, wiremock fixtures,
  and this entry only; no `src/` change. Fixtures are synthetic shapes
  from xAI's documented schema pending live capture (the live
  inclusion arithmetic is the deciding capture).
- **OpenAI direct USD provider row (Tier-2).** Chat Completions is now
  a documented Tier-2 row: with all detail legs reported (cached,
  cache-write, reasoning subset) responses judge **Computed** at the
  declared standard card — the only Tier-2 endpoint that reaches rung 2
  on the standard path. One blended `cache_write` rate judges all TTL
  writes (30m/12h sub-pricing is not modelled), `service_tier` is
  ignored, and the ≥272000-token long tier (all-tokens repricing)
  rides the `long_context` block. Docs, wiremock fixtures, and this
  entry only; no `src/` change. Fixtures are synthetic shapes from
  OpenAI's documented schema pending live capture (the long-context
  shape is docs-arithmetic synthetic by design).
- **LLM-provider circuit gate for review claims (#615, slice 1).**
  The review dispatch now checks an LLM-scoped circuit row keyed
  by the normalised `llm.base_url` origin alongside the legacy
  repository/GitHub checks, synthesising a truthful
  `CircuitOpen` (origin, retry-after, probe-in-flight) and
  requeueing flat as today. Forced probes at max-degraded age
  are single-flight: the first admission marks the probe
  pending and later claims block until an outcome lands.
  Engine outcomes record at the in-process arms — success
  before publish, Infrastructure failures counted toward the
  threshold, every probe outcome audit-emitted including
  Open→Open reopenings — so the gate learns from real runs
  (site-based: GitHub/git/publish failures never count). After
  K=3 consecutive failed probes, claimed entries sweep to
  NeedsAttention per-entry instead of requeueing; a single
  discovery re-probe per pending window still runs while
  exhausted, so recovery is found automatically.
  Thresholds are inherited
  SCHED-002 defaults, labelled PROVISIONAL pending telemetry.
- **Shared finder token pool accounting (L4 S2).** Every finder
  response now also feeds one per-review pool counter sized
  `min(ceiling − 100k verifier minimum, effective lane wall × lanes)`
  (effective wall = ceiling- and USD-clamped, as lanes actually
  run); a lane crossing 75% of the pool gets a one-shot wrap-up
  nudge, recorded per lane in captures (schema v9), and each
  running lane's C-lite floor (25% of its effective wall, bounded
  by its cap share) is tracked and released on exit. The pool
  does not stop lanes yet — the floors-aware
  drain-stop is the next slice. At the recommended 6M ceiling
  the cap equals the aggregate lane walls for B0/B1 (the
  wall×lanes term binds below the carve, so the pool adds no
  constraint beyond the per-lane walls); for B2/B3 the carve
  binds below the aggregate walls. The 75% nudge itself is
  live in every bucket.
- **L2 sampling priority order, sampled coverage, priority diet
  retention (#632).** Prep now orders the reviewable set by deterministic
  priority (hunk-bearing first, churn descending, production
  before tests/docs, name-only files last) instead of path order;
  when the priority set caps at 40% of per-lane calls, coverage
  reporting names unexamined priority files as sampled-partial —
  sampled scope never reads clean — and diet retention spends its
  verbatim slots in priority order within the bucket retain
  budget. The in-flight coverage nudge remains gated on
  seeded-defect soak evidence.
- **Due v1 review rows publish through the canonical v3 renderer
  (#517).** The finalizer's schema peek now routes persisted v1
  rows through in-memory migration (`parse_review_result_any`)
  and `publish_v3` instead of the legacy v1 renderer, which is
  retained for the M12 suites with no production caller. Applies
  to due/unpublished v1 rows at deploy and all future OCI-path
  rows until the 2.5 schema flip; already-published v1 stickies
  are unchanged (no migration sweep — same generation marker,
  update-in-place, no duplicate sticky). Migrated findings carry
  synthesised `Category: other · Confidence: 70`; the footer
  shows `Tokens: —` and discloses `Tool calls: 0` for migrated
  rows with no recorded usage (R517-B).
- **Caduceus 3.0 Phase 1 engine vertical (opt-in, default unchanged).**
  New `auto_review.engine: oci | in_process` flag (default `oci` —
  shipped sandbox worker path byte-identical). `in_process` runs the
  static review engine inside the daemon tick: OID-resolved mirror
  reads (never model-built revspecs), names-first prep with hard
  read caps, a four-rule deterministic static lane (conflict
  markers, private-key blocks, cloud credentials, credential
  assignments — snippets fully redacted), a budgeted LLM finder
  tool loop over mirror-backed repo tools, daemon-side evidence
  resolution/dedupe, and a v2 sticky-comment table. Native v2 rows
  carry `verifier: null` and are labelled "Provisional: no verifier
  yet" until the Phase 2 gate lands. The LLM client requires an
  explicit `CADUCEUS_LLM_BASE_URL` (no silent provider default;
  plain HTTP restricted to loopback/private/LAN hosts) with a
  per-model structured-output downgrade ladder. No live smoke has
  been run against a real gateway yet (spikes S1/S2 are
  operator-run).


- **Caduceus 3.0 Phase 0 foundations (no default-path change).**
  `caduceus doctor --config-check [--config PATH]` pre-scans a
  Caduceus 2.x config for keys removed or renamed in 3.0 and for
  the missing `CADUCEUS_LLM_MODEL` warning, exiting 1 when
  migration findings are present. The GitHub client sits behind an
  `AuthProvider` seam (static PAT provider, non-secret cache
  discriminants). The v2 review schema (categories, evidence,
  repro, verifier outcomes, run metadata) parses alongside v1,
  with in-memory-only v1→v2 migration and a validated history-row
  branch; v1 remains the production ingress/finalize shape. LLM
  settings are captured from the environment into `Config.llm`
  (never YAML, never serialized) with the API key denied to worker
  environments and scrubbed from errors/logs. A core-only review
  pack registry (`review::packs`) registers the finder/verifier
  pack texts for later engine wiring. All of the above is
  additive: no existing command, config key, or default behavior
  changes in 2.x.

  One transient effect on upgrade: HTTP cache keys now include
  an auth discriminant, so previously persisted ETag cache
  entries are orphaned and each watched repo pays a one-time
  conditional-GET warm-up on the first run after upgrading.

- **Same-repo reviews can run in parallel (#578).** New top-level
  `per_repo_parallelism` (default `1`) caps concurrent workers per
  repository per tick process, independently of the global
  `worker_parallelism` pool; effective same-repo concurrency per
  process is `min(global permits available, per_repo_parallelism)`
  (overlapping tick processes multiply the cap host-wide). Worker
  leases are now keyed per target (`repo:<owner>/<repo>#<pr>@<head_sha>`
  for reviews, `#<issue>` for issue fixes) instead of per repo, so
  distinct same-repo revisions overlap up to the cap while the
  identical revision is still excluded host-wide (lease acquire,
  fencing-token, and stale-takeover behaviour unchanged). Default
  `1` preserves the one-worker-per-repo bound; contended
  admissions now defer via the existing requeue path (default
  backoff 300s) instead of waiting in-tick.

### Removed

- **YAML `github_token` config rung (S3.2b) — breaking.** A
  config file still carrying a `github_token` value now fails
  to load with a migration error; tokens come from the
  `github_app` block or the `CADUCEUS_GITHUB_TOKEN`
  environment variable instead (Phase 3, spec R27 as
  amended). The env → `gh` chain is unchanged and still
  warns on the `gh` rung (S3.2a).

### Changed

- **Compact spend footer (#811).** The sticky-comment spend
  footer drops its verbose bottom lines (billed-equivalent
  essay, counted/weighted/pool line, per-rung judged split)
  for two compact lines: the cost budget at cents level
  (`Cost $X / $Y`) and one pooled tokens line
  (`Input N · Output N · Cached N` from already-tracked
  capture figures; untracked segments render `—` or are
  omitted, never synthesized — capture schema unchanged).
  The per-stage table gains a Cached column folded from
  the stage's captured responses, and its USD figures
  (stage rows and Total) render at the same cents level.
  Accounting is untouched.
- **Long-lived loop error bound is wall-clock; secondary
  rate limits type as RateLimited (#801).** GitHub
  secondary limits (403 + `Retry-After`, or a
  secondary/abuse-detection message) and primary
  exhaustion (403 + `x-ratelimit-remaining: 0`) now
  surface as typed
  `RateLimited` instead of `GitHubApi` 403, so sustained
  cooldowns pace through the cadence gate without burning
  the loop's error budget. The loop's continuous-failure
  bound replaces the 30-tick count with a 60-minute
  wall-clock streak (any non-error tick resets it), and
  `GitHubApi` 401/404 exit immediately alongside the other
  deterministic errors. Residual: an unidentified
  secondary limit, or a block outlasting the window,
  still exits once per window for the supervisor to
  restart.
- **Large-diff finder prime trim (#747 candidate).** For
  B2/B3-sized preps the finder prime keeps full diff sections
  only to a 256 KiB cumulative budget (first file excepted);
  later files are named as stubs with read tools as the depth
  path. B0/B1 primes are unchanged. Candidate pending the
  #740 paired-replay adoption gate.
- **Shared multi-entry blob cache for tool reads (#748
  candidate).** `RepoTools` blob fetches now retain every
  distinct path per run up to a 64 MiB bound (flush-all on
  overflow) instead of a single-entry cache, and `read_file`
  shares the same fetch path as `read_lines`: interleaved
  verifier evidence windows and cross-lane reads on one path
  cost one git subprocess pair per path per run. Served bytes
  are unchanged (errors never cached; validation/deny still
  first). Saves subprocesses only — sent/counted/billed token
  metering is unaffected. Pointer-substitution repeats stay
  gated on #740 paired-replay evidence.
- **Append-only history shaping (#745 2a candidate).** The
  finder loop's history diet now shapes tool results in
  final form at first append (winner selection unchanged:
  newest-per-key, priority fill, 160 KiB byte bound) and
  never rewrites already-sent messages, so each round's
  request extends the previous prefix instead of mutating
  its middle. Results kept verbatim at append stay verbatim
  even if later rounds would evict them; the token ceiling
  remains the hard bound. Candidate pending the #740
  paired-replay adoption gate; diet frequency/scope
  reduction (2b) is not included.
- **Diet plateau candidate trim 160 KiB → 80 KiB, diet form
  512 B → 256 B (#746).** The retained-verbatim byte bound
  per finder lane halves (worst-case resent plateau
  ~40k → ~20k tokens/round) and dieted bodies cap at
  256 B; bucket walls and retention keys are unchanged
  (single-lever candidate). Adoption remains gated on
  #740 paired-replay evidence (sent/counted/billed quoted
  separately, diet-recovery re-read rate first-class);
  revert = restore the two consts in `engine/loop.rs`.
- **Finder bucket token walls re-rated to the measured
  burn rate (#608).** Token walls rise from
  1.3M/1.8M/2.6M/3.4M to 2.2M/3.1M/4.0M/5.3M
  (B0/B1/B2/B3): the v8 refresh measured tok/round p95
  at 54,472 (model drift from the v4-era 31.1k basis), so
  the old walls token-bound lanes before their rounds
  budgets at measured burn. Walls are now
  rounds × measured p95 + final-pass p95 (~32k), rounded
  to the nearest 100k; rounds (40/56/72/96), calls, tool
  bytes, diet keys, the 6M review token ceiling and
  preset scaling are unchanged (frugal walls derive from
  the new bucket values). B2/B3 walls are provisional
  pending bucket-stratified refreshes.
- **`auto_review.budget_preset` scales review budgets
  (recommended | frugal | expert).** Default
  `recommended` is behaviour-identical to today (bucket
  walls as derived, 6M token ceiling). `frugal` applies a
  geometry-preserving scale (rounds ×0.6 floored at the
  measured pooled t90 of 30 rounds; tokens/calls by the
  same effective ratio, so token walls still bind after
  rounds at measured burn rates) with a 3M
  token-ceiling default; an explicit `token_ceiling`
  always wins over the preset default. `expert` keeps
  recommended walls and honours `auto_review.limits`
  per-field overrides (`rounds`/`calls`/`tokens`/
  `tool_bytes`); limits without `expert` are a load
  error. The verifier gate threshold follows the scaled
  bucket token wall. USD ceilings are deferred pending
  provider cost-format research.
- **Finder loop budgets derive from diff-size buckets
  (B0-B3).** Reviewable files and churn (added+deleted
  lines, now counted in prep) select the bucket at launch
  (B0 ≤5 files/≤250 churn, B1 ≤15/≤1500, B2 ≤60/≤6000, else
  B3), replacing the file-count SMALL/MEDIUM/LARGE tiers.
  Rounds (40/56/72/96) and token walls land together:
  B0/B1 walls (1.3M/1.8M) from the measured capture p95
  (31.1k tokens/round), B2/B3 walls (2.6M/3.4M) at the 35k
  planning rate pending large-PR captures; the verifier/
  gate threshold reads the same bucket token wall. Bucket
  edges are percentile-anchored and not yet calibrated
  from capture F/C distributions (admission logging
  pending). Embedder note: `LoopBudgets::tiered` now
  takes `(changed_files, churn)` and the `TIER_*` consts
  are replaced by `BUCKET_B0..B3` (crate is
  `publish = false`; in-tree callers updated).
- **`caduceus run --loop` loops ticks in-process (opt-in).** The
  default remains a single tick per invocation (cron contract
  unchanged). With `--loop`, tick iterations retain one dispatch
  JoinSet across iterations: admissions and dispatches keep
  flowing (paced by `poll_interval_seconds`, cancellation-aware)
  while earlier reviews are still running, bounded by the same
  pool permits and per-repo cap — so same-repo reviews admitted
  in later iterations overlap in-flight ones instead of waiting
  for each tick process to drain and exit. Shutdown drains
  in-flight tasks under a bounded timeout; folded shutdown
  errors are persisted like a tick finish, and a timed-out
  drain surfaces as a failure exit. Breaking-for-embedders note:
  `run_blocking` gained a required `long_lived: bool` parameter
  and `run_with_config` likewise; `tick_inner` is newly exported
  for loop drivers, and `Command::Run` became a struct variant
  carrying `loop_mode`. In-tree callers updated; the Python plugin
  drives the binary CLI, not the Rust API.
- **Test-only helpers relocated out of the library surface.**
  `FakeClock` moved from `caduceus::FakeClock` /
  `caduceus::orchestration::FakeClock` to the test fixtures
  (`fixtures::FakeClock`), and `caduceus::status::sample_heartbeat`
  moved into `tests/daemon/status_test.rs`. Both were test-only
  (zero production callers) and carried `allow(dead_code)`
  suppressions in `src/`; the crate is `publish = false`, so no
  downstream consumer is affected — recorded because the bounded
  re-export list in `src/lib.rs` changed.
- **`caduceus::status::live_worker_from_heartbeat` moved into the
  status tests (#623).** The test-only `LiveWorker` builder (zero
  production callers, carried `allow(dead_code)`) now lives as a
  test-local mirror in `tests/daemon/status_test.rs`; the
  staleness threshold it reads is the newly published
  `caduceus::status::HEARTBEAT_STALE_SECONDS`, the same const
  production uses. The crate is `publish = false`, so no
  downstream consumer is affected — recorded because the
  reachable `caduceus::status` surface changed.
- **Recommended finder model is now `deepseek-flash-latest`.** The
  verifier-shadow harness's model-A candidate default switches from
  `deepseek-v4.1-flash-1214-uncensored` (whose `:free` promo ends
  2026-12-19 01:00 GMT and which carries no Pro discount) to
  `deepseek-flash-latest` (Pro plan-free, 1.05M context, tool
  calling, `zdr_all_rungs` — effective once the account ZDR switch
  is on; that switch is a Pro feature and defaults Off). The engine
  still has no silent model default (R04): operators set
  `CADUCEUS_LLM_MODEL` accordingly, and the finder recommendation
  itself is documentation only; pinned `deepseek-v4.1-flash-1214`
  remains the runner-up. Finder strict emission keeps
  `reasoning_effort=none` (#614), which the new slug's catalogue
  entry lists as a supported effort. The production verifier
  (`claude-haiku-5.5` where configured) is unchanged.
- **Diet retention now scales by diff-size bucket.** The number of
  distinct coverage keys whose newest tool result stays verbatim in
  the resent history scales with the bucket (5/8/10/12 retained
  results per finder lane, smallest to largest diff); the 160 KiB
  retained-byte plateau is unchanged in every bucket. No new
  config knob. The smallest bucket keeps the former fixed cap, so
  small-diff behaviour is unchanged. Embedder note:
  `LoopBudgets` gains the public `diet_retain_keys` field and
  `BUCKET_B0..B3` widen from 4- to 5-tuples (retention keys last)
  (crate is `publish = false`; in-tree callers updated).
- **Capture records gain pooled finder-spend attribution
  (schema v6).** Each per-lane loop-stats row now carries
  its countable finder tokens, and the record adds the
  pooled total, the dominant (argmax) lane, and echoes of
  the resolved review token ceiling and bucket token wall.
  Visibility only: admission, lane stopping, and postings
  are unchanged, and nothing enforces against the new
  fields.

### Fixed

- **Pool drain actually waits for in-flight runs, and drain
  timeouts are reported (#878).** `Pool::drain` dropped each
  acquired permit immediately, so it cycled free permits and
  returned at once while runs were still in flight, and it
  always returned an empty timed-out list (the listener's
  drain-timeout warning could never fire). Drain now holds
  acquired permits until the wait ends (complete only when
  every admission finished) and logs `pool_drain_timed_out`
  with the outstanding-permit count at the deadline; the
  listener's dead warning path is removed. Second-signal
  escalation now lives in a spawned watcher owning the signal
  streams, so it survives the listener future being dropped
  (e.g. the caller's `select!` completing on the tick arm)
  instead of depending solely on the cancellation token. The
  caller awaits the tick future after cancel in both modes so
  one-shot finalization (cache flush, persistence) completes
  instead of being dropped at the cancel instant.
- **A watched repo answering 404 no longer exits the daemon
  (#833).** The labeled-issue poll aborted on the first repo
  error, so one renamed/deleted slug (or a transient GitHub
  404) escaped the tick as `GitHubApi` 404 and the long-lived
  loop exited immediately — every other watched repo stopped
  being served, and a supervisor restart re-hit the same slug
  on the first tick. A per-repo poll 404 now records a
  `RepoNotFound` poll diagnostic for that repo and the poll
  continues with the remaining watched repos (pages already
  classified for the 404 repo stay in the outcome; a
  mid-pagination 404 abandons only that repo's remaining
  pages). `tick_error_exits` no longer treats `GitHubApi` 404
  as an immediate-exit deterministic failure (401 unchanged);
  any other escaping 404 warn-and-continues under the existing
  60-minute continuous-error window. `docs/cli.md`'s exit
  contract updated to match.
- **OCI reviews now render USD spend like trusted-host runs.**
  The worker engine built its config from test defaults (no USD
  ceiling or rates), so OCI result meta stamped zero pooled /
  ceiling USD and the host footer hid the Cost column and line
  entirely. The host-resolved ceiling + standard-rate cards now
  ride the worker budgets wire; the worker transplants them onto
  its engine config (token-ceiling and preset fallbacks
  preserved) so the same governor enforces and the same meta
  stamps on both execution paths.
- **OCI startup recovery no longer kills still-running loop runs.**
  Step 3.1 reconciliation ran on every long-lived tick iteration,
  so the first iteration after a run's cohort-mates finished
  stopped containers the retained join set still supervised
  (SIGTERM → 10 s grace → SIGKILL, exit 137). Recovery now runs
  on the first iteration only (one-shot invocations still
  reconcile), and each teardown now logs an
  `oci_reconcile_teardown` warning with run id, container id, row
  state, and reason. Fold-in: `DiskPressureGuard` now swaps in a
  fresh watchdog root token on Breached→Healthy recovery (tokens
  minted during a breach stay cancelled), so post-recovery runs
  are no longer born-cancelled.
- **Credential broker files move to a daemon-private
  directory (#786).** The per-invocation token file and
  credential-helper script were written to the shared
  system temp dir (predictable `caduceus-credtoken-<pid>-<n>`
  names, 0600 files but a world-traversable directory);
  they now live in `<state_dir>/cred-tmp/<ulid>/` (0700 at
  both levels, ULID-named, removed with the invocation),
  mirroring the OCI env-file transport. Broker behaviour
  is unchanged: same file-based delivery (replayable
  across credential fills), same no-broker-on-failure
  semantics.
- **`caduceus run --loop` no longer crash-loops on transient tick
  failures.** A tick error in long-lived mode previously exited
  the process, so a GitHub secondary rate limit (plain 403)
  killed every incarnation within seconds and the supervisor
  restarted it into the still-cooling limit. Transient failures
  now warn and retry in-process; terminal or deterministic
  local errors (corrupt state, bad config) still exit
  immediately, and 30 consecutive failed ticks exit non-zero so
  persistent failures surface instead of looping forever.
- **TrustedHost migration wording corrected (#789).** The
  `doctor --config-check` migration finding for
  `executor_mode: trusted_host` claimed the executor "is gone"
  and 3.0 review "is OCI-only" while TrustedHost is still the
  default today. The finding now states the 3.0 target-state
  removal, that TrustedHost remains the default today, and
  that `sandbox:` has no effect under it today. Wording only
  — no behaviour change; executor removal remains Phase 6
  (#777).
- **Spend footer stage rows render per-stage tokens/USD (#682).**
  The Mockup A Spend & tokens table previously dashed every
  per-stage Tokens/Cost USD cell pending the split; finder
  (lanes pooled), verifier, and synth token legs plus judged
  micro now thread from the meta build into the rows. Absent
  legs still render `—` (never zero), legs whose responses
  lacked a total render qualified parts (`≥ prompt …,`
  `completion …`), pooled totals are unchanged, and
  captures bump to schema v14 (legs serde-defaulted,
  visibility only).
- **Fast-merged PRs no longer lose their auto-review to the CI
  gate.** With `require_ci_pass` (default), discovery previously
  waited for a poll that observed the head's CI green; a PR
  merged inside that window (or while CI was still pending)
  was never admitted. Pending or absent CI now admits
  immediately; only heads whose CI is already known-red are
  held back (durably, as before), and ambiguous CI payloads
  (new `CiRollup::Unknown`) still defer fail-closed. The
  `review_skipped_ci_pending`
  event and its discovery counter are retired. Draft gating
  and `cancel_if_merged` suppression are unchanged.
- **Tiny positive `log_max_bytes` values are rejected at config
  load (#472).** A positive value below the 4096-byte floor would
  rotate on nearly every record; it is now a config error
  (`log_max_bytes must be 0 (disable rotation) or >= 4096`).
  `0` still disables rotation.
- **`processor.log` rotation never splits a record (#474).**
  The size-rotating writer only rotates at record boundaries:
  while a partial write is in flight, the rotation check (and
  its retry) is suppressed until the record completes, so one
  JSON line can no longer straddle the live/archive boundary.
- **Rotation failures now emit an in-log structured `WARN`
  (#470).** Alongside the stderr note, the writer queues a
  `log_rotation_failed` WARN line into `processor.log` itself
  (flushed once the in-flight record completes), so the failure
  is visible in the log operators actually read — once per
  failure episode.
- **A failed `processor.log` rotation now retries instead of
  turning rotation off.** A transient rotation failure latched
  rotation off for the process; the writer now keeps appending and
  retries rotation after a bounded number of further writes
  (1024), recovering without a restart (CAD-78). This supersedes
  the "turns rotation off for that process" wording in the 2.3.0
  entry.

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
  `review list` (optional `owner/repo` filter on `list` preserves the
  old status scoping). Scripts that called `review status` should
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
  an existing file on upgrade. Per-PR discovery skip events
  (`review_skipped_already_complete` and sibling skip lines) emit at
  `DEBUG`; the per-tick `review discovery complete` stats line remains
  the INFO aggregate. A failed rotation keeps appending and turns
  rotation off for that process. Opening the log deletes archives
  numbered above `log_keep_files` (capped at 1024). `hermes caduceus
  logs` still reads only the live file; older lines are
  `processor.log.N`. Persistent PR-list 404 spam was already
  circuit-gated (#455). Closes #454.
- **HTTP conditional cache is bounded.** `<state_dir>/cache/http.json`
  caps at 512 entries / 32 MiB with LRU eviction; puts coalesce until
  flush (tick end + Drop); oversized legacy caches self-heal on open
  without operator action. Conditional GET / 304 reuse is unchanged.
  Closes #453.
- **`oci-runs/` no longer accumulates forever.** The tick's retention
  pass now prunes `<state_dir>/oci-runs/<run_id>/` directories older
  than `run_retention_days` (same window as `runs/` transcripts and
  state-dir backups), with a 1-hour subtree-mtime freshness floor and
  a non-terminal `oci_runs` row guard so in-flight runs are never
  touched. A dispatch that aborts before the container starts
  (pass_env validation, env-file write, probe artifact failure) also
  removes the just-created run dir, so pre-container aborts leave no
  debris. Closes #452.

### Security

- **`serde_json` bumped to 1.0.157** for RUSTSEC-2026-0650 / 0649 /
  0659.

## [2.2.0] - 2026-12-06

### Added

- **Cancel-on-merge for Auto Review (default on).**
  `auto_review.cancel_if_merged` (default `true`) cancels reviews when
  the PR merges after admission — pre-dispatch quiet skip, in-flight
  run-scoped watcher at `merge_poll_interval_seconds` (default `30`),
  and finalize that skips sticky publish with
  `review_skipped_pr_merged`. Set `cancel_if_merged: false` to restore
  dispatch-run-and-publish-on-merge. See `docs/auto-review.md`.

### Fixed

- **PRs-disabled (or gone) watched repos no longer spam per-tick WARNs.**
  A pulls-list `404` is classified with a one-shot repo GET
  (`pr_surface_disabled` vs `repo_unreadable`), persisted under the
  isolated `repository_pr_surface` circuit scope, and skipped until the
  existing `circuit_open_interval_seconds` re-probe. Discovery and the
  rerun listener share one PR list per slug per tick. Transient failures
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
  (RUSTSEC-2026-0258), `webpki-roots` 1.0.12 /
  `rustls-webpki` 0.103.17 (RUSTSEC-2026-0381 / 0382), `url` 2.5.9
  (RUSTSEC-2026-0592), `tokio` 1.54.1 (RUSTSEC-2026-0386),
  `rustix` 1.1.6 (RUSTSEC-2026-0486).
- **`rusqlite` bumped to 0.43** (bundled `libsqlite3-sys` 0.40) for
  RUSTSEC-2026-0459 / CVE-2026-119375 (SQLite WAL page-cache disclosure).
- **Dependabot version updates** and a `cargo-audit` CI job added so
  future RustSec findings are caught in-repo.

## [2.1.0] - 2026-12-01

### Fixed

- **Doctor OCI identity probe is hermetic.** Doctor suites stub
  `_probe_oci_engine` and `_binary_on_path` so installed-but-unreachable
  Docker/Podman engines no longer flip exit code 2 on unrelated checks.
- **Bridge signal-forward test uses a unique pidfile** under `tmp_path`
  instead of a shared `/tmp` path that left stale readiness state.
- **Release canary surfaces cargo build failures** (exit code and stderr)
  instead of a misleading missing-binary assertion after a failed build.
- **`uv sync` installs the test group by default** so pytest matches the
  documented bootstrap without `--group test`.
- **Operator-visible investigation-removal strings** now say `v2.0.0
  (#331)` instead of `N+1`, matching the release notes.
- **OCI executor fast-path tests inject a missing engine binary** so
  readiness refuses before any real `docker info` call. Release runners
  have Docker installed; the previous host-dependent timing bound
  flaked under parallel `cargo test` load.

### Added

- **`migrate-state --to-sqlite` imports Auto Review sidecars.** The four
  JSON review files (`review_queue`, `review_state`, `review_history`,
  `review_ci_rejections`) load into empty SQLite tables with CLI row
  counts. Non-empty review tables are skipped so leftover JSON cannot
  overwrite newer SQLite rows. Docs cover the switch and rollback.

### Changed

- **AGENTS.md rewritten** as a minimal contributor guide: `scripts/` is
  allowed, the autonomous-merge clause is gone, the gate uses nextest,
  and local-build rules document `TMPDIR` plus `--target-dir <repo>/target
  -j 6`.
- **Hygiene:** removed tracked `libcfg_test.rmeta`, dead helpers, status
  phase-count duplication, and merged duplicated 2.0.0 CHANGELOG
  Security/Added headings.
- **Comment vocabulary purge:** DAR / Phase / N+1 / plan-code / issue
  citations removed from `src/` and `tests/` comments (fixtures untouched).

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
  archives non-terminal investigation rows (queued / in_progress /
  awaiting_review → `skipped` + `investigation_archived`). See
  [docs/migration.md](docs/migration.md).
- **SQLite schema 10.** Stores written by this release (including the
  Auto Review CI-rejection table) will not open on an older binary.
- **Host networking removed from the OCI sandbox.** `sandbox.network`
  accepts `none` (default, loopback only) or `unrestricted` (the
  engine's isolated bridge). Host networking (`--network host`) is
  structurally unrepresentable. Migration: use `none` unless you
  explicitly need bridge networking; do not expect host-network
  semantics from `unrestricted`.
- **Bare `caduceus` prints help and does not tick.** A no-argument
  invocation used to rewrite to `caduceus run`; it now prints clap
  help and exits 0. Schedulers must call `caduceus run` explicitly.
  Closes #415.
- **`sandbox.reserved_host_disk_mb: 0` now disables the host
  disk-pressure watchdog** (previously rejected as invalid). Any
  positive value is the free-space floor in MB (default `2048`); `0`
  means no sampling and no enforcement. Closes #245.

### Security

- **rustls bumped to 0.23.46** (Dependabot alerts 2–5:
  GHSA-h2v8-394m-p7vv, GHSA-w44r-93j7-qv28, GHSA-c8m5-c952-6cm4,
  GHSA-vp88-798v-h67f). Lockfile-only transitive bump via reqwest's
  `rustls-tls` feature; Caduceus APIs unchanged.
- **rustls 0.23.45** (earlier in this cycle) addressed the TLS 1.3
  record-alignment advisory for the 0.23.13–0.23.44 range.
- **Fork trust posture documented.** Fork review executes
  attacker-controlled content (fork head SHA, diff, repo metadata);
  the containment, credential-path analysis, and the operator opt-in
  contract (including the private-fork case) are documented in
  `docs/security/fork-trust-posture.md`, with DAR §11.2 updated and a
  new §11.4 pointer. Corpus fixtures `15-17` certify the fork
  injection vectors through the existing adversarial-escape harness.
  Closes #337.

### Added

- **Auto Review CI gate (default on).** New
  `auto_review.require_ci_pass` (default `true`) admits a PR head only
  when combined commit statuses + check runs are green, or when no CI
  is reported at all. Pending checks defer with
  `review_skipped_ci_pending` (re-evaluated every poll). A failing
  head is recorded in `review_ci_rejections` / SQLite schema v10 and
  later polls emit `review_skipped_already_complete` without another
  CI call. Set `require_ci_pass: false` to restore fire-on-push. A
  schema-10 store will not open on an older binary. Closes #435.

- **Status surfaces review pipeline activity (#433).** `caduceus status`
  / `status --json` schema `7.8.0` adds zero-filled `review_phases`,
  read from the configured review backend without opening the store.
  Human
  output lists `review phases:` and annotates tick-in-flight when live
  workers outlast the last completed tick. Hermes `/caduceus-status`
  now shows live workers (including `#pr/N` → `#N`), Reviews/Workers
  lines, stale-heartbeat warn, finished review counts, and
  tick-in-flight wording so a mid-flight review is no longer reported
  as idle. Review counts are read in place (no store create or sqlite
  migration). A corrupt review queue is noted in human and chat output
  without failing issue status, and a live worker outranks a historical
  review failure in the chat verdict. `hermes caduceus status` remains
  a binary passthrough. Closes #433.

- **`--json` on wrapper doctor and binary `queue reprocess`.** `hermes
  caduceus doctor --json` emits a machine-readable report (per-check
  status, category, detail, next action, and internal detail, plus a
  top-level `severity` that mirrors the human 0/1/2 exit codes exactly);
  the human report and the exit codes are unchanged. `caduceus queue
  reprocess --json` joins reset/remove/show on the versioned `queue/1.0`
  envelope with an `action: "reprocess"` payload (previous and new
  generation). `caduceus queue remove --json` already existed and is
  unchanged. Setup help on both surfaces now cross-references the other
  meaning of the word (`caduceus setup` = config generator for
  standalone installs; `hermes caduceus setup` = binary build + bridge
  seeding), and the README standalone-install section says the same.
  Closes #417.

- **`hermes caduceus logs` surfaces the daemon log, run transcripts, and
  the doctor report.** A new wrapper subcommand reads the diagnostic files
  the daemon already writes instead of making the operator remember the
  state-dir layout: `processor.log` (default: the last 50 lines,
  `--follow` streams, `--tail N` overrides, `0` = whole file),
  `runs/<run_id>.log` (`--run <RUN_ID>`), and `doctor.json` (`--doctor`,
  pretty-printed). Missing state dirs or targets print a clear diagnostic
  and exit 1; a malformed run id exits 2; credential-shaped lines are
  redacted through the existing `_redact` filter; `--json` emits a
  machine-readable envelope. The `caduceus` binary is unchanged — it has
  no log surface, so this is a wrapper-only convenience. Closes #416.
- **Shared CLI display policy for `status`, `queue`, and `review`.** One
  gate (`stdout is a TTY && TERM != dumb && NO_COLOR absent`) decides
  between the legacy plain rendering and an interactive one: Unicode
  glyphs on status-bearing rows, 16-colour ANSI, aligned table columns
  with a bold header, and width-aware wrapping with a hanging indent.
  Piped, CI, `NO_COLOR`, and `TERM=dumb` output is byte-identical to
  before — zero ANSI bytes, no glyphs, no wrapping, tab separators
  intact — so the `caduceus-daemon-ops` grep labels (`phases:`,
  `queued:`, `live workers:`, `blocked issues:`, `next head:`) and every
  `--json` envelope are unchanged. Wrapping never truncates: an
  unbreakable token overflows rather than losing bytes, and the width
  probe falls back to 80 columns when it cannot measure a terminal.
  Closes #413.
- **Doctor display layer.** `hermes caduceus doctor` renders Unicode
  status glyphs and ANSI color when stdout is an interactive TTY, aligns
  the check-name column, and wraps long detail lines to the terminal
  width with a hanging indent. Piped or CI output is unchanged — the
  exact `[OK]`/`[FAIL]` plain-text lines with zero ANSI bytes — so log
  grepping and the release-canary doctor classifier keep working. Exit
  codes 0/1/2 are unchanged. Closes #412.
- **Doctor 2.0: chained OCI doctor + tick freshness.** `hermes caduceus
  doctor` now also runs the binary's `caduceus doctor --json
  --skip-canary` (verdict mapped: READY → OK, UNAVAILABLE → WARN — every
  trusted-host box returns UNAVAILABLE because OCI checks did not run)
  and a tick-freshness check reading `last_tick_started` from `caduceus
  status --json` (WARN past 5 minutes, FAIL past 30 — the cron job fires
  every 2 minutes). Both render in the same unified report; WARN is
  advisory and never changes the exit code, so the 0/1/2 contract holds.
  The binary's `doctor --json` / `status --json` contracts are read-only
  inputs, never altered. Closes #414.
- **Per-generation comment publication.** New
  `auto_review.publication_mode` (`update` (default) | `new_comment`)
  chooses how re-reviews reach the PR: `update` keeps PATCHing the
  single sticky comment (with the #393 banner); `new_comment`
  publishes a fresh comment per review generation and never edits
  history. Markers are generation-tagged
  (`<!-- caduceus-auto-review gen=N -->`) so crash-heal and marker
  adoption stay exactly-once per generation in both modes; unknown
  values fail the config load. Closes #394.
- **Fork trust policy + quarantine fetch.** `auto_review.fork_policy.allow_fork_prs`
  (per-repo opt-in list, default empty → fail-closed) lets opted-in
  repos review fork PRs through a per-PR quarantine clone: cloned from
  the trusted base URL, SHA-anchored fetch from the fork URL, merge
  base computed inside, removed at terminal status or by a per-tick
  orphan sweep with a forensic `.removed` marker. The Phase-1
  single-origin mirror path for non-fork PRs is unchanged, and denied
  forks keep the Phase-1 `review_skipped_fork_unsupported` event
  byte-for-byte. Closes #337.
- **Review observability CLI.** `caduceus review status
  [<owner/repo>] | list | show <owner/repo> <pr> [--json]` reads the
  review stores (queue, per-`(repo, pr)` state, history) on BOTH state
  backends with a versioned `review/1.0` JSON envelope and the full DAR
  §13 per-row field set; `show` parses history `result_json` documents
  defensively (older schema versions surface raw with a `parse_error`,
  never back-migrated). `execution status` is derived from the latest
  same-generation history row's `ReviewResult.status` and is
  deliberately distinct from `verdict`. Closes #318.
- **DAR §13 event catalog assertion.** `review_event_catalog_test`
  pins every structured review event name to its §13 literal at one
  seam (`caduceus::runtime::audit::review_events`), keeping
  `review_failed_verdict` and `review_execution_failed` textually and
  structurally distinct (AC3). Closes #318.
- **Review mutation-violation enforcement.** A review worker that
  modifies tracked files or daemon control files (`worker-prompt.md`,
  `review-worktree.json`) now fails terminally: the review entry routes
  to `NeedsAttention` with a recovery hint pointing at the preserved
  worktree, the retry budget is not burned, and a
  `review_mutation_violation` event is emitted. Closes #306.
- **ReviewResult verdict-consistency validator and review result
  ingress.** The review worker's result document is now fully
  validated: `review` present iff `status` is `success`; `verdict`
  must be `fail` iff at least one finding is `blocking`; finding
  paths must be repo-relative (no leading `/`, no `..`, no control
  characters) and 1-based lines require a path. Every rejection —
  including unknown `schema_version` values — is an execution
  failure classified `FailureClass::Worker` and burns normal retry
  budget (DAR §8). Closes #305.
- **Review worker prompt and OCI review sandbox profile.** The review
  worker prompt is sectioned and trust-separated in a fixed order
  (daemon policy and output schema trusted first; PR metadata,
  merge-base diff, repository context, and PR discussion untrusted and
  fence-escaped), with deterministic per-section byte budgets measured
  on fence-escaped text — a 1 MiB diff skip threshold, 64 KiB metadata,
  256 KiB repository context, 64 KiB discussion (tail-sampled), and a
  2 MiB total backstop. A diff over budget skips the run via the
  structured `review_skipped_oversized_pr` event, never consuming the
  normal worker retry budget. The OCI sandbox host-path allow-list is
  now target-aware: PR-review worktrees are admitted only under
  `<repo_storage_root>/worktrees/review`, and a review profile resolver
  (`resolve_review_sandbox`) fails closed on non-PR targets while
  asserting the DAR §6.4 posture. The dispatch wiring itself is #339.
  Closes #303.
- **CLI reference page.** `docs/cli.md` documents every `caduceus`
  subcommand and flag, exit codes, JSON envelope versions, locking and
  refusal semantics, and the `hermes caduceus` wrapper surface; the
  README CLI section and the Operator's Manual index link to it. The
  plugin skill now covers all four queue actions including `queue
  reprocess`. Closes #264.
- **Auto Review documentation.** User guide, config reference,
  migration guide, operator recovery cookbook, and release notes for
  Auto Review (PR-revision code review). The canonical engineering
  spec is `docs/architecture/auto-review.md`; the new operator page is
  `docs/auto-review.md`. Closes #325.
- **Queue inspection and removal CLI.** `caduceus queue show
  [<owner/repo#n>] [--json]` lists every entry as a human table (or
  full detail including the finalization checkpoint) with a versioned
  `queue/1.0` JSON envelope; `caduceus queue remove <owner/repo#n>
  [--dry-run] [--force] [--json]` drops a queue entry entirely —
  refusing `InProgress` / `AwaitingReview` / `Done` by default and an
  active claim file always, never touching the worktree, claim file,
  remote branch, or PR. The `hermes caduceus` wrapper now passes
  `queue`, `worktree-gc`, and `migrate-state` through to the binary
  and forwards `--json` on `status`. Closes #265.
- **Hardened per-run OCI baseline** (non-weakenable, both engines):
  `--memory-swap` pinned equal to `--memory` (no swap doubling), bounded
  engine logs (`--log-opt max-size=10m max-file=3`), explicit resolve-time
  denial of devices, engine/runtime socket mounts, and host namespace
  sharing, bounded daemon-side diagnostic log capture (1 MiB cap) under
  `<state_dir>/oci-runs/<run_id>/engine.log`, and resource floors
  `tmpfs_mb >= 1` / `shm_mb >= 1` so a zero tmpfs size cannot silently
  apply an engine-default unbounded size.
- **Host disk-pressure watchdog.** `sandbox.reserved_host_disk_mb` is now
  consumed as a free-space floor sampled every 30 s across the
  device-ID-deduped filesystems hosting the state dir, repo storage, and
  OCI output dirs. On breach, in-flight OCI work is terminated via the
  existing stop path and new OCI dispatch is refused with a typed
  `OciDiskPressure` error until the reserve recovers (256 MiB hysteresis).
  This is a host-level mitigation — `/workspace` remains a host bind mount
  with no per-container byte quota.
- **Auto Review domain types.** `caduceus::review` now defines the
  Phase-1 review domain model — `ReviewTarget` (immutable
  `(repository, PR, head SHA)` identity with persisted merge-base
  context), `ReviewState` (per-PR current pointer with the monotonic
  `review_generation` publication guard), and the
  `ReviewResult`/`Review`/`Finding` worker contract with strict serde,
  snake_case enums, and parse-time field caps. Foundation for the Auto
  Review epic (#290); no behaviour change yet. Closes #292.
- **Review worktree mode.** Review worktrees are materialised as
  disposable, non-pushable detached-HEAD checkouts at the exact PR
  head SHA against the daemon-owned bare mirror — no issue-dispatch
  branch artefact — carrying a versioned `review-worktree.json`
  metadata sidecar with the frozen `base_sha` / `base_ref` /
  `merge_base` for merge-base (three-dot) diffing. A review reaper
  reclaims stale entries via `worktree-gc` / the tick. Closes #299.
- **Phase-1 fork gate for PR discovery.** Fork PRs — and PRs whose head
  repository cannot be identified, such as deleted head branches — are
  skipped before admission with a structured
  `review_skipped_fork_unsupported` event. The gate is unconditional:
  there is no configuration to enable fork review in Phase 1. Closes
  #316.
- **Auto Review configuration block.** New `auto_review:` config section
  (`enabled`, `draft_pull_requests`, both default `false`) opts a daemon
  into automatic PR review; enabling it requires `executor_mode: oci`
  with a valid `sandbox:` section (TrustedHost + `enabled: true` now
  fails config load with an actionable error). New top-level
  `max_reviews_per_tick` (default `worker_parallelism * 4`, `0` =
  unbounded) bounds per-tick review admission. `ticket_label_investigation`
  is deprecated: explicit config use now emits a warning; the key is
  removed in a future release. Closes #320.
- **Target-neutral worker boundary.** The executor/supervisor boundary
  now carries a `WorkTarget` — `Issue(IssueWorkTarget)` keeps the
  historical issue payload (byte-for-byte env and supervisor argv
  compatibility) while `PullRequest(ReviewTarget)` carries the frozen
  review identity with no synthetic issue key and no branch name.
  Review runs export `CADUCEUS_WORK_TARGET=pr` plus
  `CADUCEUS_PR_NUMBER` / `CADUCEUS_PR_REPO` / `CADUCEUS_PR_BASE_SHA` /
  `CADUCEUS_PR_HEAD_SHA`; `CANONICAL_WORKER_ENV_VARS` is now the union
  of the issue and PR path sets. The worker bridge is mode-aware: PR
  runs resolve only the mode-correct result path and never synthesise
  a legacy result (missing result file = execution failure). Closes
  #346.
- **Review persistence stores with atomic v8 activation.** Three
  sibling review-era stores land under BOTH state backends: the
  sibling review queue (entries keyed by the canonical
  `owner/repo#pr@head_sha` form of a persisted `ReviewTarget`
  including `merge_base`, with the issue queue's claim lifecycle
  mirrored into a separate `review-claims/` directory), the
  per-`(repo, pr)` `ReviewState` store (all DAR §3 fields including
  the monotonic `review_generation`, upserted with a never-regress
  CAS guard), and the append-only `review_history` (identity =
  `review_run_id`, unique per completed run; the
  `(repo, pr, head_sha)` tuple is deliberately NOT unique and the
  verbatim version-tagged `ReviewResult` JSON blob is the canonical
  durable result). The store envelope activates atomically:
  `SCHEMA_VERSION` 7→8 (new `review_queue_entries` / `review_state` /
  `review_history` tables + indexes, structural `v7→v8` migration
  step) and the JSON `state.json` envelope 1→2 with an in-place
  accept-and-upgrade of v1 files — a pre-#295 binary hard-fails on
  review-era state on both backends. Same-SHA dedup is a read path
  (`last_reviewed_head_sha` + active-queue check), never a history
  uniqueness constraint. Known follow-up (owned by the Auto Review
  epic): `migrate-state --to-sqlite` does not carry the JSON review
  sidecar files across a backend switch (shipped in 2.1.0). Closes #295.
- **Review claim-uniqueness and crash-recovery verification.** New
  integration tests prove the review pipeline's concurrency and
  crash-recovery guarantees: single claim per `ReviewTarget` under
  concurrent admission; container-kill recovery with no orphan review
  claims (issue #371); restart-mid-publish with no duplicate comment;
  out-of-order completion with stale-generation suppression; and
  terminal paths (mutation violation / head-SHA gone / PR gone /
  oversized diff) that survive restart without burning the worker
  retry budget. Closes #314.

### Changed

- **README reframed around the two core jobs; operator prose slashed.**
  The README now leads with Caduceus's two flows — automated PR review
  (sticky PASS/FAIL verdicts, `/caduceus review` re-review) and
  handoff-ticket implementation (`autofix` label → worktree → harness
  → PR) — instead of framing the project as "labeled issue → PR"
  with review as an afterthought. The ~400 lines of OCI implementation
  minutiae (env-file mechanics, identity matrix, watchdog internals,
  reference-image walkthrough) and the duplicated replacement-install
  manual were cut; the README now points at the wiki, migration guide,
  and certification doc instead. The operator-facing auto-review guide
  (`docs/auto-review.md`) lost its internal "DAR §" cross-references
  and the stale "Phase 1 / Phase 2" framing, and now documents fork
  review via `auto_review.fork_policy.allow_fork_prs` as the shipped
  feature it is (previously described as having "no config knob").
- **Bare `caduceus` help behaviour** (see Breaking above). Closes #415.
- **Bare `hermes caduceus` shows help.** Invoking `hermes caduceus` with no
  subcommand now prints the full help to stdout and exits 0 (git-style)
  instead of failing with an argparse "the following arguments are required"
  error on stderr. The usage line shows `COMMAND ...` instead of the cramped
  `{...}` choice list, the subcommand help strings are tightened to consistent
  imperative phrasing, and a three-example epilog is added. `--help`, every
  subcommand, every flag, passthrough forwarding, and all non-zero exit codes
  are unchanged. Closes #411.
- **Readable `/caduceus-status` chat output.** The slash command now renders an
  emoji verdict line (✅ healthy / ℹ️ working / ⚠️ failures / ❌ corrupt state),
  tick times as local wall clock plus relative age instead of nanosecond ISO
  strings, decoded tick outcomes (`idle304` → "Idle — GitHub 304, no changes",
  unknown labels verbatim), a quiet `Queue empty` line or a compact table of
  the non-zero operational phases, and omits the rate-limit line when it is
  unknown. `caduceus status --json` and the wrapper CLI are untouched, and
  `_redact`/`_truncate` plus the binary-missing and non-zero-exit diagnostics
  are unchanged. A blank line terminates the queue table so GFM renders it as
  phase rows only instead of absorbing the trailing count, `Next:` and
  rate-limit lines. Closes #410.
- **Configurable git author identity.** `git_author_name` and
  `git_author_email` now resolve per field through explicit config, host git
  config, and the `Caduceus Daemon <caduceus@daemon.local>` fallback. Closes
  #210.

### Fixed

- **Release canary no longer writes git identity into the developer clone.**
  The canary's identity preflight rewrote repo-local
  `git config user.name/user.email` to `Hermes Agent
  <barkleyassistant@gmail.com>` whenever the checkout's HEAD author
  differed, silently mutating any clone that ran the test suite once —
  and failing under any other identity. The preflight is removed: this
  repo enforces no committer identity, and the canary asserts nothing
  about the host clone. Tick commits were never affected; they resolve
  identity through the daemon's own cascade (`git_author_name` → host
  global config → `Caduceus Daemon <caduceus@daemon.local>` default).
- **Re-review updates are visible on the PR.** The sticky review
  comment is edited in place, which made a re-review easy to miss.
  Every re-publication (review generation > 1) now prepends a
  `> [!IMPORTANT]` banner naming the reviewed short SHA and the
  generation; the first publication keeps the current body. Closes
  #393.
- **Finished-run artifacts are now retained, not kept forever.**
  `<state_dir>/runs/` (worker transcripts, archived results,
  dry-run previews, heartbeats) had no retention at all — files
  accumulated for the install's lifetime. The same
  `run_retention_days` window (default 30 days) that sweeps
  state-dir backup archives now also prunes finished-run
  artifacts. A heartbeat-freshness guard (skip anything whose
  mtime is within the last hour, mirroring the worktree-GC
  liveness rule) makes it impossible for the sweep to delete an
  in-flight run's heartbeat and let GC reap a live worktree.
  Closes #403.
- **`run_retention_days` now actually prunes state backups.** The
  documented config knob had zero consumers since the crate scaffold;
  the `prune_backups` function built to consume it was never called.
  The tick now sweeps the state dir's timestamped backup and
  corruption archives (`state.json.bak-*`, `state.json.corrupt-*`,
  `state.db.corrupt-*`, `state_meta.json.corrupt-*`) older than the
  window (default 30 days). The phantom `state.db.bak-` prefix is
  removed (no writer ever existed; operators' manual
  `state.db.backup-*` files are untouched), and the cutoff math is
  saturating so a huge window can no longer panic the tick. Closes
  #402.
- **`hermes caduceus` now exposes the binary's full command set.**
  The wrapper registers `run` and `review` REMAINDER passthroughs
  (previously argparse `invalid choice` errors for operators), with a
  dedicated 2h subprocess bound for `run` (a tick supervises workers
  for minutes; the 15s passthrough default would kill a live run).
  A new drift-guard test parses the clap `Command` enum from
  `src/cli/mod.rs` and asserts the wrapper's subcommand tree covers it
  exactly, so a future binary subcommand fails CI instead of breaking
  operators. Closes #389.
- **`review list` and `review status` now show each entry's own
  verdict.** The verdict column is derived from the entry's latest
  same-generation history row's `ReviewResult` document (mirroring the
  derived execution status), so superseded SHA entries no longer
  display the PR's current verdict — historical FAIL reviews render as
  `fail`. Entries with no completed run fall back to the PR's last
  verdict; unreadable (old-schema or malformed) result documents
  surface as `-`/null per the defensive-parse contract. Closes #387.
- **E2E fixtures no longer orphan `git daemon` processes on interrupted
  runs.** `GitDaemon::start` now holds an exclusive `flock` on
  `<fixture-root>/git-daemon.lock` for the daemon's lifetime and writes
  `<fixture-root>/git-daemon.pid` right after spawn. Every start first
  reaps leftovers from previous runs that died hard (SIGKILL, abort,
  crash): for ownerless stale roots (lock free) whose pidfile points at
  a live `git daemon` serving exactly that root's base-path, the daemon
  is killed and the root removed. Identity is checked via
  `/proc/<pid>/cmdline` (Linux) or `ps -ww` (macOS), so an unrelated
  process is never signalled and a live test's root is never touched.
  Closes #383.
- **`caduceus run` now initialises file logging.** The CLI `run`
  handler — the entry path the cron pulse wrapper and bare `caduceus`
  invocations actually take — never called `logging::init`, so
  `<state_dir>/processor.log` was never created: the structured log
  stream, and even the handler's own git-identity warning, were
  silently dropped because no tracing subscriber was installed. The
  handler now initialises logging right after config resolution —
  mirroring the documented `tick::run` order — and flushes the
  non-blocking writer before `std::process::exit`. Closes #386.
- **Finalize-path GETs no longer fail on a benign 304.** The ETag-cached
  GitHub client answers an unchanged list/state GET with HTTP 304 plus
  the cached body; eight status checks (PR-list and comment-list reads
  across the finalize path, crash-resume reconciliation, and the
  trigger verifier) treated any non-200 as a failure, so a finalize
  retry or crash-resume on an unchanged URL failed permanently. All
  eight now parse the cached body exactly like a 200. Closes #396.
- **PR merge-status poll no longer fails on a benign 304.** The
  GitHub client's ETag cache legitimately answers an unchanged PR
  with HTTP 304 plus the cached body; the merge-status poll treated
  any non-200 as a failure, so the Auto Review finalizer classified
  the poll as a publish failure and retried with exponential backoff
  forever — the sticky PR comment never appeared. A 304 now parses
  the cached body exactly like a 200, so merged and closed states
  survive unchanged. Closes #385.
- **Successful ticks now project the real next-allowed-poll time.**
  The tick's success path recorded `next_allowed_poll_at` with a
  hard-coded poll interval of 0, so after every successful tick
  `caduceus status` showed a "next allowed poll" in the past — the
  tick's own start time. The configured `poll_interval_seconds` is
  now threaded through, so the field shows when the cadence gate
  actually opens next. Display-only: the gate itself reads
  `last_tick_finished`, never `next_allowed_poll_at`.
- **Cadence-skipped ticks no longer slide the poll gate.** A tick
  skipped by the cadence gate recorded its own timestamp as
  `last_tick_finished`, re-arming the window from the skip: with the
  default `poll_interval_seconds: 120` and a 2-minute cron, every
  invocation landed inside the freshly-slid window and skipped again —
  a silent, permanent poll loop. A `SkippedCadence` outcome now
  records only its outcome for `caduceus status`; `last_tick_finished`
  and `next_allowed_poll_at` keep the last completed tick's values, so
  the gate measures from real work. Closes #384.
- **Live OCI certification suite: image precedence and exit-code
  readback (issue #252).** The shared live-test fixture now applies
  `CADUCEUS_LIVE_TEST_IMAGE` (the reference image) to every test;
  only `image_neutrality_custom_unrelated_image_live` reads
  `CADUCEUS_LIVE_NEUTRALITY_IMAGE` and scopes it to its own sandbox,
  so CI legs no longer run the bulk of the adversarial suite against
  alpine. `run_container` parses the first space-separated field of
  `docker inspect` (not the whole three-field string), restoring the
  authoritative exit-code readback for OOM/cancellation/timeout
  assertions. The `oci-live-certification` job also runs under a new
  `ci` nextest profile with a JUnit emitter, so the failure-diagnostics
  artifact is real.
- **Status commands in non-Hermes shells.** `hermes caduceus status` (and
  every adapter subcommand shelling out to the daemon binary) no longer
  fails with `no configuration source found` in shells that do not export
  `HERMES_HOME`. The adapter now injects its computed default into the
  child environment only when the variable is unset; explicit overrides
  (multi-profile hosts) are preserved and a deliberately-empty value
  still reaches the binary's guard. Closes #263.
- **Completion-gated discovery dedup for Auto Review.** The daemon now
  persists `ReviewState.last_reviewed_head_sha` when a review COMPLETES
  (in `run_review_claim`, before the terminal `Done` transition), not
  only at publication finalization. Previously the tick's 5.6 finalizer
  ran before the drain completed the review, so the next tick's 5.5
  discovery re-admitted the identical head SHA (generation bump +
  publication reset), the completed row was suppressed by the
  stale-generation guard, and the worker re-ran the same SHA every tick
  with no sticky comment ever published. Dedup now holds from completion
  onward and the next tick publishes the run it was built for. Closes
  #333.
- **Executable-script fixtures no longer flake with `Text file busy`.**
  `tests/fixtures/script.rs::write_executable_script` writes the fake
  engine/stub script and pre-flights one exec before returning, retrying
  the transient `ExecutableFileBusy` (ETXTBSY) that Linux `execve()`
  reports for a file whose write fd was just closed under parallel test
  threads. `oci_provenance_test` flaked with shuffled failure names
  (failing ~1/3 of isolated runs) despite its fsync workaround; the
  shared helper now backs the OCI adapter, readiness, lifecycle-stub,
  and env-file fixtures.
- **`test_doctor_cli_dispatches_json_flag` is hermetic-CI safe.** The
  test exercises both the parser-dispatched `--json` and human paths
  through a single `args.func(args)` invocation per path, wrapping
  each call in `try ... finally: _runtime.reset_dispatcher()`.
  `reset_dispatcher()` resets `_runtime._subprocess_run` and
  `_runtime._HERMES_PATH` to their defaults, which wipes the cron stub
  installed by `_stub_cron_runtime` (that helper writes the two
  attributes directly, not via `monkeypatch.setattr`). On a hermetic
  CI runner with no `hermes` on `PATH`, the second invocation's
  `_doctor_check_cron_capability` then invoked real `subprocess.run`
  and raised `CronCapabilityError`, mapping to a
  `host-capability-unavailable` fail and `max_severity = 2`, breaking
  the `assert rc == 0` on the human path. The test now re-stubs the
  cron runtime between the two invocations, mirroring the
  `_healthy_install` setup and preserving the test's intent (both
  paths through the real parser→dispatcher→handler chain). Local
  hosts with `hermes` on `PATH` were unaffected; CI was
  deterministic. Closes #417.

## [1.0.0] - 2026-08-08

### Added

- **Scheduler leadership.** A single leader is elected per host with
  TTL-based leases. Followers defer to the leader's tick, eliminating
  the dual-tick race that v0.1.0 silently tolerated.
- **Bounded concurrency.** Up to N workers run in flight at once per
  cron tick (bounded-across-the-tick), and a single repository never
  runs two workers concurrently. Replaces the host-wide tick lock.
  Closes #107. Closes #109.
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
  before each external side effect (push, comment, close, merge-detect)
  and resumes from the last checkpoint on restart. A crash mid-PR no
  longer re-runs the side effect.
- **Reconciler for ambiguous side effects.** When the daemon restarts
  mid-PR, it queries GitHub for the current state and only re-runs the
  side effects that didn't land.
- **SQLite state backend switch.** migrate-state --to-sqlite imports
  the JSON queue into the SQLite store and flips state_backend to
  sqlite in the operator's config. Closes #110.
- **Human-review lifecycle.** Pull requests can be placed in a
  human-review-required state that pauses auto-merge and records the
  operator's review decision.
- **OCI executor.** A trait-shaped executor seam with an OCI-backed
  implementation handling mount configuration, secrets, network policy,
  and lifecycle. Replaces the v0.1.0 in-process command runner.
- **Isolation policy enforcement.** The executor enforces a read-only
  root filesystem, an explicit secret allowlist, a deny-by-default
  network policy, and a baseline image.
- **Production configuration bootstrap.** `caduceus setup` generates a
  non-secret configuration with a deterministic token resolution chain.
- **Transactional Hermes scheduling.** The cron-side dispatcher uses a
  hermes-cron CLI subprocess with a JSON-string response contract,
  replacing the unreliable cronjob-MCP path.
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
- **Hermes lifecycle tests.** A real Hermes host fixture drives the
  end-to-end happy path and common operator workflows.
- **Release-binary canary.** The full test suite runs against the
  release artifact, not just the debug build.
- **Operator documentation.** Architecture, configuration, installation,
  plugin lifecycle, CI, public-voice, and Hermes-integration guides
  published in the GitHub wiki.
- **Per-tick claim cap.** `max_issues_per_tick` bounds how many queue
  entries a single tick will claim before returning, so wall-clock per
  tick is predictable. Default `worker_parallelism * 4`; `0` opts into
  the unbounded drain-the-queue behavior. Closes #108.

### Changed

- **Source tree restructured.** The flat `src/` from v0.1.0 is now
  organised by subsystem, with eight oversized modules split by
  responsibility. Planning-era narration and dead references to task
  numbers have been stripped from comments.
- **Doctor output rewritten.** `hermes caduceus doctor` now groups
  findings by severity and surfaces the actual fix, not a category code.
- **Tests reorganised.** Tests live in `tests/<subsystem>/` subfolders
  with a topic-based naming scheme.

### Fixed

- **Dual-writer transcript race.** The daemon no longer opens the run
  transcript; the supervisor is the sole writer of
  `<state-dir>/runs/<run-id>.log` (worker stdout+stderr). Previously
  the daemon re-opened the same path with `truncate(true)` to capture
  supervisor diagnostics, silently clobbering worker bytes written
  before its open. Supervisor stderr now inherits to the daemon's
  stderr. Closes #134.
- **Supervisor stdout capture.** The supervisor now pipes worker stdout
  into the bounded transcript alongside stderr (byte-interleaved, one
  shared writer) instead of discarding it. Previously worker stdout was
  sent to `/dev/null` and only stderr was captured. Closes #126.
- **Supervisor cancel/DONE race.** The daemon-side protocol loop drains
  the worker's `DONE` frame before firing the cleanup cancel, so a
  worker that exits 0 cleanly is no longer reported as cancelled. The
  cancel path still wins when fired while the worker is alive and no
  DONE is pending. Closes #130.
- **Supervisor hidden-command dispatch.** The hidden
  `__worker-supervisor` token is now matched only as the first argument
  after the binary name, not anywhere in `argv`, so a copy-pasted
  debugging recipe can no longer accidentally drop a normal CLI
  invocation into supervisor mode. Closes #129.
- **Status exit codes.** Every status call now exits with the documented
  code instead of always returning 0.
- **GitHub auth token resolution.** The daemon now resolves the GitHub
  token through the full chain (config → env → `gh auth token`) and
  degrades gracefully when absent instead of panicking.
- **Cron dispatcher wiring.** The Python plugin calls the hermes-cron
  CLI subprocess and parses the JSON response, replacing the cronjob-MCP
  path that silently lost dispatch on Hermes upgrades.
- **Worker environment injection.** The supervisor injects the required
  `CADUCEUS_*` env vars into the worker subprocess so state and config
  resolve consistently.
- **Worktree lock cleanup.** The daemon removes the empty `.worktrees/.lock`
  file on every exit path — normal, panic, or SIGKILL. The dirty-check
  also tolerates an empty `.worktrees/` directory when no worktree is
  registered. Operators no longer need to manually `rm` the lock file
  between failed dispatches.
- **Investigation finalization checkpoint.** The investigation
  finalization path now persists `InvestigationReady` /
  `InvestigationCommented` checkpoints (queue + SQLite) around the
  findings comment, mirroring the code-ticket durable-checkpoint
  pattern. A crash after the comment no longer re-dispatches the
  worker and posts a duplicate comment. Closes #120.
- **Code-ticket pre-PR queue checkpoints.** The code finalization
  path now persists a durable queue `FinalizationCheckpoint` at
  `ResultValidated` / `Committed` / `Pushed` as well as `PrCreated`
  (SQLite first, then queue), mirroring the #120 pattern. A crash
  after a commit or push resumes at the recorded stage instead of
  re-dispatching the worker and creating a duplicate branch/commit.
  Closes #119.
- **Supervisor ACK gate.** The supervisor spawns the worker only after
  the daemon ACKs the `READY(pgid)` frame, so no worker process exists
  before the PGID is confirmed. Closes #125.
- **Supervisor frame length validation and partial-header reads.** The
  supervisor's stdin readers now validate the frame length against
  `MAX_FRAME_BYTES` before allocating, and use `read_exact` for the
  4-byte header so a partial read can no longer be parsed as a length
  prefix. A malformed `0xFFFFFFFF` header or a truncated header from a
  crashed/hostile worker is rejected without a multi-GB allocation.
  Closes #127. Closes #128.

### Security

- **Adversarial isolation tests.** Escape, leak, network, and
  cancellation tests verify the executor cannot reach the host
  system, leak secrets into the worker environment, or escape the
  network policy.
- **OCI isolation end-to-end.** The executor enforces the isolation
  policy at the container boundary: a positional-engine rule requires
  every engine flag to appear before the image, and the adversarial
  suite runs against the real executor, not a mock.
- **Network policy.** Outbound traffic from the executor is
  allowlist-only by default.
- **Mount and secret allowlist.** The executor refuses to mount
  non-allowlisted paths or load secrets outside the explicit allowlist.

### Known Limitations

- **Environment-dependent integration tests.** A handful of tests
  expect the `caduceus` binary on the default `PATH` and a healthy
  `doctor` run. CI runs them in a controlled environment; on a bare
  host, put the binary on `PATH` first. These are environment
  dependence, not regressions.
- **Linux is tier-1.** macOS builds and runs, but is not exercised in
  CI before a release. Windows is not supported.

## [0.1.0] - 2026-07-15

Initial public release. Supports a single host and worker, PAT
authentication, JSON state, dry runs, investigation tickets, and Hermes Agent.

### Added

- Rust daemon, Python reference bridge, and Hermes plugin.
- Dry-run and investigation-ticket workflows.
- Migration with `caduceus migrate-state` and corruption
  recovery with `caduceus recover-state`.
- Worker supervision, claim and heartbeat handling, and a nonblocking
  whole-tick lock.
- An operator migration guide, later superseded by the wiki's
  State-Recovery page.

### Known Limitations

- One issue is processed per host-wide tick; a slow worker blocks
  later work.
- Authentication uses a personal access token only.
- State is JSON, written atomically with `temp + fsync + rename`.
- `caduceus status` exit codes were not mapped to the CLI contract;
  every status call exited 0 regardless of outcome.
- The release did not include runtime tests for code and investigation
  success, partial PR-response retry, timeout with a grandchild, or
  concurrent worker execution.

### Security

- Did not publish a security contact or disclosure policy.

[Unreleased]: https://github.com/jrpbuilds/caduceus/compare/v2.3.0...HEAD
[2.3.0]: https://github.com/jrpbuilds/caduceus/releases/tag/v2.3.0
[2.2.0]: https://github.com/jrpbuilds/caduceus/releases/tag/v2.2.0
[2.1.0]: https://github.com/jrpbuilds/caduceus/compare/v2.0.0...v2.1.0
[2.0.0]: https://github.com/jrpbuilds/caduceus/releases/tag/v2.0.0
<!-- 1.0.0 was finalized in-tree on 2026-08-08 and never published as a Git tag. -->
[1.0.0]: https://github.com/jrpbuilds/caduceus/blob/main/CHANGELOG.md#100---2026-08-08
[0.1.0]: https://github.com/jrpbuilds/caduceus/blob/main/CHANGELOG.md#010---2026-07-15
