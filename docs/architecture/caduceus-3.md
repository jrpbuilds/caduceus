# Caduceus 3.0 — living architecture

Status: **Draft** (Phase 0 section Accepted for vertical; later phases are
outlines until their gates). Trunk-based: phases 0–5 merge to `main`
incrementally; `main` is 3.0-dev from Phase 0. No 2.4.0. Short cutover
branch only for the breaking tail (Phase 2.5 flip + Phase 6 deletions).

Companion planning (Project store, not shipped): preflight decision
register, build breakdown, rolling-wave PM. As-built Auto Review map:
[`auto-review.md`](./auto-review.md).

**Architecture baseline (K4 / R03):** the *build-breakdown corrected
target* — mirror-backed tools, daemon-config lab commands, banded
confidence gate, engine behind flag, sticky + Check Run — not the raw
design-brief sketch.

**GitHub App (K1 / Option A):** `caduceus-review` (ID 6214891) is
**public**, owned by `@jrpbuilds`. Installable on `@jrpbuilds` and
`Barkway-app` as separate installations. Never re-privatise after org
install.

---

## Decision log (R01–R52)

Nygard-lite. Status: Accepted unless noted. Supersede; do not rewrite.

| ID | Decision | Status | Default / consequences |
|---|---|---|---|
| K1 | App ownership | **Done** | Public, `@jrpbuilds`-owned (Option A); transfer rejected |
| R01/K2 | Branch/release | Accepted | Trunk phases → `main`; no 2.4.0; cutover branch only for breaking tail |
| R02/K3 | GitHub structure | Accepted | Dateless `3.0.0` milestone; phase epics JIT; `size/S\|M\|L`; no board |
| R03/K4 | Architecture baseline | Accepted | Breakdown target via this spec PR |
| R04 | LLM env surface | Accepted | Env-only: `CADUCEUS_LLM_MODEL` required (no silent default), fixed `CADUCEUS_LLM_API_KEY`, optional `BASE_URL`, optional verifier override; no synth override v1; never YAML |
| R05 | Reasoning knob | Accepted | No user effort env; per-stage profiles in code; operator budget ceiling only |
| R06 | Config renames/fates | Accepted | `auto_review`→`review` (drop `enabled`), `worker_timeout`→`run_timeout`, `max_retries_per_issue`→`max_attempts_per_review`, `worker_instruction`→`review.instruction`, keep `publication_mode` |
| R07 | Auth seam | Accepted | Seam-forward trait; v1 single App + single installation (multi-install discovery later) |
| R08 | State backend | Deferred (Phase 4) | Prefer SQLite-only writes + one-time JSON import; confirm live backend before change |
| R09 | Additive state fields | Deferred (Phase 4) | Nullable `check_run_id` + reserved `review_id` via `#[serde(default)]` |
| R10 | Mirror-backed tools | Accepted | Engine tools read mirror@head; no review worktree on engine path |
| R11 | LLM transport | Accepted | Chat Completions only, buffered; tool-less model ⇒ loud doctor fail |
| R12 | Structured output | Accepted | Always validate daemon-side; request json_schema where supported |
| R13 | LLM retry | Accepted | ×3 on 429/502/503/504 honouring `Retry-After`; request timeout ≠ run deadline |
| R14 | Engine flag | Accepted | `review.engine` default `oci` until cutover |
| R15 | Prep chunking | Accepted | Per-file; >256 KiB diff file skipped; skip manifest in Phase 1 spec |
| R16 | Budgets | Accepted | Product constants (12 rounds / 40 calls / 1 MiB…); degrade on exhaustion |
| R17 | Operator ceiling | Accepted | Optional token ceiling; no $ enforcement v1 |
| R18 | v1→v2 history | Accepted | In-memory migrate; `category: Other`, confidence 70 + `legacy`; never rewrite blobs |
| R19 | Synthesis | Accepted | Template synth v1; LLM synth later with fallback |
| R20 | Finder lanes | Accepted | 3 lanes; candidate cap 25/lane |
| R21 | Confidence gate | Accepted | Banded: confirmed ∧ ≥70 persists; 40–69/uncertain → warning; <40/refuted → dropped; final = `min(finder, verifier)`; blocking requires confirmed |
| R22 | Verifier context | Accepted | Per-finding fresh context v1 |
| R23 | Inline PR comments | Accepted | Deferred past 3.0.0 |
| R24 | Presentation | Accepted | Sticky table + Check Run canonical |
| R25 | Check conclusions | Accepted | `failure` iff Fail, `success` iff Pass, `neutral` skipped/superseded; never `REQUEST_CHANGES` |
| R26 | Check lifecycle | Deferred (Phase 4) | State×event table in Phase 4 section |
| R27 | PAT posture | Accepted | Delete YAML `github_token` rung at cutover; env→`gh` deprecated; App-configured ⇒ App-exclusive hard-fail |
| R28 | App key naming | Deferred (Phase 3) | PEM env wins else 0600 path; never inline |
| R29 | 401 refresh | Deferred (Phase 3) | Refresh-retry-once (GET/PATCH; POST only on 401) |
| R30 | JWT crate | Deferred (Phase 3) | Default `jsonwebtoken` 12 + `rust_crypto`; S5 settles |
| R31 | Empty `watched_repos` | Needs Jake (Phase 3) | Proposed: all installation repos — surprise risk |
| R32 | Lab commands | Accepted | Daemon config only v1; never PR-head |
| R33 | Fork lab | Accepted default with note | Preflight recommends separate deny-by-default `lab_fork_policy`; breakdown default follows `allow_fork_prs` — decide at Phase 5.2 |
| R34 | Lab network | Accepted | Two-phase only (drop single-phase shortcut) |
| R35 | Lab cache | Accepted | No cache mount v1; no shared cache |
| R36 | Lab effort | Deferred (Phase 5) | Config default; allowlisted rerun may raise to `high` |
| R37 | Repro | Accepted | Deterministic v1 (trusted profile test at base vs head) |
| R38 | Lab image | Deferred (Phase 5) | `lab-php`, amd64-only, pull-policy reuse |
| R39 | Lab suite | Accepted | Full suite v1; separate lab resources |
| R40 | Private deps | Accepted | Unsupported v1 (non-goal) |
| R41 | TrustedHost | Deferred (Phase 6) | Delete with `worker_command`; OCI required iff lab enabled |
| R42 | Hermes | Accepted intent | Delete from repo at Phase 6; spin-out adapter only if maintained (Jake leaning yes — schedule Phase 6) |
| R43 | Findings-as-issues | Accepted | Not in 3.0.0; App must not request Issues-write |
| R44 | Voice gate | Accepted | Keep; `Comment` channel reused for annotations |
| R45 | Dead sandbox resolver | Deferred (Phase 5.3) | Delete `resolve_review_sandbox` during lab spec work |
| R46 | Packs | Accepted | Core + PHP/Laravel in 3.0.0; rest evidence-driven |
| R47 | Manifest `setup` | Accepted | Post-3.0.0; interim = manual App registration |
| R48 | Reference image | Deferred | Keep cert probes decoupled from bridge; delete result-writing scripts |
| R49 | Non-goals lock | Accepted | Out of 3.0.0: webhooks, hosted/SaaS, GraphQL, central multi-install, L3 packs, egress allowlist, shared cache, $ enforcement |
| R50 | Eval corpus | Deferred (Phase 2.4) | Before 2.5 flip |
| R51 | Cost display | Deferred (Phase 4) | Tokens + tool calls + wall time + models in check/sticky footer |
| R52 | Parity/rollback | Deferred (Phase 2.5) | Written criteria before default flip |

---

## Target architecture (corrected)

```
host daemon (one-shot tick, cron-invoked — unchanged model)
  ├─ discovery (poll, head-SHA identity, CI gate)          [kept]
  ├─ prep: mirror-backed changed files, per-file diffs,
  │        discussion, prior findings, repo rules          [new]
  ├─ engine (in-process, no container):
  │    finder lanes → dedupe → verifier + gate → synthesis [new]
  ├─ lab (OCI, when profiled): setup (network) →
  │    test (offline) → optional repro@base                [extended]
  └─ publish: sticky table + Check Run (bot identity)      [extended]
```

Sequencing: **decouple → narrow → delete-last.** Legacy OCI review path
stays behind `engine: oci|in_process` (default `oci`) until cutover.
Autofix leaves the product; Hermes leaves the repo at Phase 6 (adapter
optional later). Review-only.

---

## Phase 0 — Foundations

Status: **Accepted** (kickoff 15 Dec 2026 Europe/London)  
Goals: seams and scaffolding with **no operator-visible behaviour change**
on default paths. Exit: living spec merged, steps 0.1–0.5 green under
AGENTS.md gate, Phase 0 epic closable when children land.

### Non-goals (Phase 0)

- Engine / App keygen / install / OCI lab / Hermes deletion
- Enforcing config renames/removals on `Config::load` (doctor preview only)
- Switching finalize / worker ingress to FindingV2
- Wiring packs into `review_prompt.rs`

### Frozen facts

- Repo: `jrpbuilds/caduceus` @ `v2.3.0` (`main`)
- Config: `deny_unknown_fields` on `RawConfig`; load chain in
  `src/infra/config/load.rs`
- Auth: PAT chain via `resolve_github_token`; `Client.token: Option<String>`
- Review schema: `REVIEW_SCHEMA_VERSION = 1`; `parse_review_result`
- Doctor: `Command::Doctor` → readiness; no `--config-check` yet (added here)
- Packs / AuthProvider / FindingV2 / `CADUCEUS_LLM_*`: absent before this PR

### Steps

| Step | What | Where | Size | Acceptance |
|---|---|---|---|---|
| 0.1 | Config migration pre-scan + `doctor --config-check` | `src/infra/config/migration_3_0.rs`, `load.rs`, `cli/mod.rs`; `tests/config/migration_3_0_test.rs` | S | Preview scan reports renames/removals; load of valid 2.x YAML unchanged |
| 0.2 | `AuthProvider` + `StaticTokenProvider`; cache discriminant | `src/github/client/auth.rs`, `client_core.rs`, `cache.rs` | M | Same Bearer behaviour; `cache_key` includes auth tag; `token()` preserved for tests |
| 0.3 | Finding schema v2 + in-memory v1 migrate | `src/review/mod.rs` (+ history branch); tests | M | `parse_review_result` still v1-only; `parse_review_result_any` migrates; no store rewrite |
| 0.4 | LLM env scaffolding + scrub needle | `config/mod.rs`, `error.rs`, `fixtures.rs` | S | Env-only; missing model does not fail OCI load; scrub redacts `CADUCEUS_LLM_API_KEY` |
| 0.5 | Pack registry skeleton (`include_str!`) | `src/review/packs/` | S–M | Core finder+verifier packs; `select_packs` → core-only; prompt path unchanged |

### Acceptance (phase)

```bash
mkdir -p "$HOME/.cache/build-tmp"
export TMPDIR="$HOME/.cache/build-tmp"
cargo fmt --check -- --config-path rustfmt.toml  # or project default
cargo clippy --locked --all-targets --target-dir target -j 6 -- -D warnings
cargo nextest run --locked --all-targets --target-dir target -j 6
uv run pytest -q tests/plugin/ tests/integration/bridge_test.py
```

### Open questions → later gates

- R08 live backend (json vs sqlite) — Jake `caduceus status` before Phase 4
- R31 empty `watched_repos` — Jake confirm at Phase 3
- R33 fork-lab policy — Phase 5.2
- R42 Hermes spin-out maintenance — record at Phase 6 schedule

### Deferred black boxes

Phases 1–7 outlined below; elaborate one phase ahead at each gate.

---

## Phase 1 — Engine vertical (static review by the in-daemon engine)

Status: **Accepted** (15 Dec 2026 Europe/London, Phase 0 gate;
adversarial-design-review rulings B1–B14 added 15 Dec 2026,
Jake sign-off).
Goal: one PR reviewed end-to-end by the new in-daemon engine and
published as a sticky table. Auth is still the existing PAT (the 0.2
seam means App auth later is a provider swap). The legacy
OCI/OpenCode path stays available behind `engine: oci|in_process`
(default `oci`, R14); this phase adds the `in_process` branch beside
it and deletes nothing.

### Non-goals (Phase 1)

- Verifier lane, banded confidence gate, parallel finder lanes, LLM
  synthesis (all Phase 2; `verifier: null`, template summary here)
- GitHub App auth (Phase 3), Check Runs (Phase 4), OCI lab (Phase 5)
- Default flip to `in_process` and legacy-path deletion (Phase 2.5)
- Config block rename `auto_review:` → `review:` and load-time
  enforcement of the 3.0 migration tables (Phase 6; the doctor
  prescan stays preview-only). The engine key therefore lands under
  the shipped block name as `auto_review.engine` (interim name;
  R06/R14 rename deferred to the Phase 6 config cut)
- Reading `.caduceus/REVIEW.md` / `.cursor/BUGBOT.md` repo-rule
  prose — **not read in Phase 1 at all** (decision below)
- Live-provider eval corpus and threshold calibration (Phase 2.4)

### Frozen facts (from Phase 0, verified at `61da490`)

- `FindingV2` / `ReviewResultV2` / `RunMeta` shipped (Phase 0.3):
  daemon fingerprint `id` (`f_` + 32 hex, line bucketed by 10),
  verdict derived daemon-side and checked against the wire field,
  `parse_review_result_any` migrates v1 in memory; history rows
  already validate the v2 branch. Production ingress/finalize are
  still v1-only — step 1.4 switches the finalizer to
  `parse_review_result_any`.
- Packs: `src/review/packs/` registry, core-only selection
  (`select_packs`), contract = packs render in the trusted zone,
  output-schema section always after packs.
- LLM env (Phase 0.4): `LlmConfig` resolved from `RawEnv`;
  `CADUCEUS_LLM_MODEL` required only at in-process engine entry
  (`require_model()`), never at load; key name passes `denied_name`
  by exact-list deny only (hardened in step 1.2, below).
- Mirror: `BareMirror` ensure/fetch/`fetch_sha`/merge-base only;
  no tree/blob/grep helpers yet. Fork PRs already route through a
  per-PR quarantine clone usable as a bare mirror handle.
- Legacy review path: whole-PR diff over a 1 MiB cliff
  (`MAX_REVIEW_DIFF_BYTES`), worktree materialisation, executor
  dispatch, v1 result file, v1 sticky renderer. All retained
  byte-for-byte on the `oci` branch.

### Decisions taken at this gate

- **Repo-rule prose (preflight §7.3): not read.** Neither head- nor
  base-SHA `REVIEW.md`/`BUGBOT.md` content enters prep in Phase 1.
  Head-sourced prose is attacker-controlled instruction; base-SHA
  reading is deferred until a later phase decides it deliberately.
  PR content can therefore never select packs, tools, budgets, or
  rules. (Design input: Project-store diff-security doc,
  SEC-PACK-03.)
- **LLM egress (preflight §7.4):** diff hunks for `.env*` paths
  (except exactly `.env.example`) are skip-manifest entries
  (`secret_file`) and their bytes never reach the prompt; the
  `RepoTools` likewise refuse `.env*` reads/search hits. Prep and
  prompt text pass through `scrub` plus exact-value redaction of
  the resolved LLM key (and GitHub token when known) before
  egress. Operators are told in the changelog/docs that review
  content leaves to the configured `{base_url}` gateway. No
  secret-scanner is built in Phase 1.
- **Mirror resolution by OID (R10 hardened):** tools and evidence
  resolution enumerate the tree at the pinned SHA
  (`git ls-tree -z -r`), look the path up in that listing, and
  read the blob by OID (`git cat-file`). No `<sha>:<path>`
  revspec is ever built from model input, and no filesystem path
  is read — a symlinked blob reads back as link text. Tool calls
  carry only `{path}` / `{pattern}`; mirror handle and SHA are
  bound daemon-side from the validated `ReviewTarget`.
- **Candidate cap (R20 applied early):** at most 25 candidate
  findings per run survive conversion/dedupe in Phase 1
  (single lane; the per-lane cap generalises in Phase 2.2).
- **Static lane exception to R21:** the deterministic static lane
  (step 1.1 companion, below) may emit Tier A `blocking` findings
  with `verifier: null` in Phase 1. This matches the LLM lane in
  Phase 1 (no verifier exists until 2.1); the 2.1 gate spec must
  state whether static findings are verifier-exempt or verified.
- **Category taxonomy:** the single Phase 1 finder may emit any
  pack category; `source_finder` is the constant `"core"`.
  Style/docs findings are never `blocking` (daemon downgrades
  them to `warning`, per the core pack rubric).
- **401 handling:** an LLM 401 is an operator configuration fault
  — terminal classification, no retry, scrubbed message. 429/5xx
  retry per R13; 400/404 never retry.
- **Doctor:** `--config-check` exit semantics unchanged. One
  advisory warning when the raw config explicitly selects
  `engine: in_process` and `CADUCEUS_LLM_MODEL` is unset/blank.
  No LLM reachability probe in Phase 1 — deferred to Phase 2
  (#504) by the B13 ruling below; R11's probe keys off
  `engine: in_process` only when it lands.

### Adversarial design review rulings (15 Dec 2026, Jake sign-off)

Recorded after the independent adversarial review of the Phase 1
design set (`caduceus-3-phase1-design-adversarial-review.md`,
blockers B1–B14). These rulings amend the sections above where
they conflict; dispositions per blocker live in the Phase 1
sole-writer log.

- **B6 — static lane KEPT.** The trimmed four-rule deterministic
  lane (§1.1 companion, catalogue below) is in Phase 1 scope as
  written; hardening proceeds within that trimmed scope only.
- **B7 — provisional-publish ruling (supersedes the static-only
  R21 exception above).** In Phase 1 there is no verifier, so
  *all* blocking findings — LLM finder and static lane alike —
  persist gate-off until Phase 2.1. Blocking severity is
  provisional: the template summary and sticky MUST label the
  review provisional/gate-off, and calibration must stratify
  these rows as gate-off (never pooled with verified rows). The
  locked marker wording (Jake, 15 Dec 2026 21:36 Europe/London)
  is exactly "Provisional: no verifier yet" in both the template
  summary and the sticky heading.
  Confidence in Phase 1 rows is finder-reported, not post-gate.
- **B10 — no silent LLM endpoint default.** When
  `engine: in_process` and `CADUCEUS_LLM_BASE_URL` is unset, the
  engine entry fails terminally (`LlmApi` status 0,
  `NotConfigured` semantics) — the daemon never falls back to a
  public provider origin or sends the operator key/diffs there.
  HTTP (non-TLS) base URLs are allowed only for loopback,
  private/link-local addresses, single-label hostnames
  (container DNS), and `.local`/`.lan`/`.internal`/`.home`
  suffixes; HTTPS is allowed for any host. No live smoke until
  this behaviour is in.
- **B4/B13 — capabilities accepted as per-process for Phase 1.**
  The structured-output downgrade ladder is cached per model in
  process memory only; FAIL-DROP gateways (200 + prose) are an
  accepted Phase 1 blindness, with daemon typed decode as the
  real gate. Persisted capabilities are a Phase 2 follow-up
  (#503); `doctor --llm-probe` is deferred to Phase 2 (#504) and
  no probe claim is made in Phase 1. The decision-log Phase 1
  exit criterion is amended accordingly.
- **B9 — degradation contract (binding for 1.5b).** Budget
  exhaustion runs one forced final tool-less synthesis call
  (inside the wall-clock deadline, outside the tool-call
  budget) over gathered evidence; a degraded completion is
  labelled "incomplete review" in the summary. No `RunMeta`
  schema change in Phase 1.
- **m1 — lane id.** `source_finder` is `"core"` for the LLM
  finder everywhere in v2 rows and this spec (the shipped pack
  id); static findings remain `"static:<rule-id>"`.
- **B5/B8 capture shapes.** `PrepBundle` is a serializable
  snapshot (serde; replayable without live GitHub/mirror) and
  prep owns added-line parsing. Step 1.4 freezes a
  `CandidateCapture` record (finder-raw confidence, proposed
  severity, evidence-resolved flag, drop/downgrade reasons)
  pre-gate; the Phase 2 gate consumes capture, not bare
  findings, so pre-gate values survive first v2 rows.
- **B11 — value redactor.** A process-wide registry of resolved
  credential values (≥8 chars, longest-first) consulted inside
  both shipped `scrub` and logging `redact`, registered at
  config/token resolution. Name-based needles remain as the
  first-shape defence; the registry covers bare echoed values.
- **B14 — prep load bounds.** Names are enumerated first; diffs
  load only until the raw caps in the Budgets table. Files
  classified by path alone (secret/lockfile/vendor/generated
  suffix) never load a diff subprocess. Cancellation is checked
  between files; an in-flight git call is bounded by the
  per-call runner timeout (documented limitation).

### Budgets (product constants in code, R15/R16)

| Bound | Value |
|---|---|
| Per-file diff included in prep | ≤256 KiB; larger → skip manifest `{path, reason, bytes}`, run continues |
| Files included in prep | ≤200 changed files; overflow → skip manifest (`too_many_files`) |
| Raw changed files named in prep (B14) | ≤1000 names enumerated; beyond → `too_many_files` manifest entries without loading diffs |
| Total diff bytes loaded in prep (B14) | ≤64 MiB cumulative; beyond → remaining files skipped (`oversized_diff`) without loading |
| Engine prompt total | ≤2 MiB (`MAX_PROMPT_BYTES` ceiling); per-file diff sections drop from the tail with a daemon-authored note |
| PR body / discussion in prompt | ≤64 KiB each (discussion tail-sampled, most recent kept) |
| `read_file` tool result | ≤64 KiB per call |
| `search` tool result | ≤100 hits |
| Tool loop | ≤12 rounds, ≤40 calls, ≤1 MiB tool-result bytes, wall-clock deadline + cancellation token |
| LLM response body | ≤2 MiB buffered; oversized → scrubbed error, no partial parse |
| Retry | 3 retries after the first attempt (≤4 sends) on 429/500/502/503/504 honouring `Retry-After` seconds (capped 60 s; HTTP-date form ignored → backoff); never on 400/401/404. Schema-downgrade resends are bounded by the ladder (≤3 extra sends). Not-configured (status 0), 400/401/404, and oversized-body (413) are terminal |
| Candidate findings | ≤25 per run (R20) |

Skip reasons (prep-owned, one classification shared by the LLM
and static lanes): `oversized_diff`, `lockfile`, `generated`,
`vendor`, `secret_file`, `binary`, `too_many_files`. Generated =
`// Code generated … DO NOT EDIT` marker in the diff head, or
minified/map suffixes (`.min.js`, `.min.css`, `.map`); vendor =
path components `vendor/`, `node_modules/`, `target/`; lockfile =
the known lockfile basenames/suffixes. Mode-only and deleted
files carry no diff text and no added lines.

### Steps

| Step | What | Where | Size | Acceptance |
|---|---|---|---|---|
| 1.1 | `PrepBundle` {target, PR title/body, discussion, changed files with per-file diffs + parsed added lines (new-side numbers), skip manifest, prior findings}; mirror helpers `list_tree`/`read_blob`/`grep`/`diff_files` (raw, `-z`); per-file chunking replaces the 1 MiB cliff. Companion: deterministic static lane over prep added-lines only (`static:<rule-id>` findings; v1 catalogue in the step spec) | `src/review/engine/prep.rs`, `static_analysis.rs`; `src/repo/mirror.rs` | M | Oversized/generated/secret files skipped with manifest entries, run completes; static lane deterministic and infallible |
| 1.2 | `ChatClient` trait + reqwest impl modelled on the GitHub client (same-origin auth only, redirects never followed with auth, bounded bodies, scrubbed + value-redacted errors); bounded retry (above); usage capture as `Option`; structured-output downgrade ladder strict → non-strict → `json_object` → text extraction, outcome not trusted — daemon typed decode is the gate (R12). No new deps. Also: `CADUCEUS_LLM_*` prefix + `*PRIVATE_KEY*` forwarding deny | `src/llm/{mod,client,types}.rs` | L | Wiremock pins request shape, retry/no-retry matrix, usage, no key material in errors |
| 1.3 | `RepoTools` (`read_file`/`list_files`/`search`/`file_diff`) over mirror@head_sha, OID-resolved, extended path safety, caps above, every result UNTRUSTED-labelled | `src/review/engine/tools.rs` | M | Traversal/symlink/foreign-SHA tests; `.env*` denied |
| 1.4 | Single-finder slice: prep → prompt (packs trusted, schema after packs, untrusted zone labelled + fence-escaped via `sanitise_fences`) → candidate JSON (validate; one repair retry) → daemon evidence resolution + conversion → template summary → derived verdict → `ReviewResultV2` → history → finalizer. Includes the finalizer switch to `parse_review_result_any` and the `review show` v2 branch | `src/review/engine/{mod,prompt,finder,synth}.rs`; `per_review.rs` branch; `finalize.rs`; `cli/review.rs` | M | Fake-client end-to-end produces a valid native v2 row; v1 rows unchanged |
| 1.5 | Tool loop + budgets (split: 1.5a loop mechanics, 1.5b evidence resolution + budget degradation). Rounds/calls/bytes/deadline constants above; `parallel_tool_calls: false`; tool calls accumulated by `id`; evidence citations resolve to daemon-served snippets only (model-typed quotes never published); exhaustion ⇒ one final tool-less "emit findings now" call over gathered evidence, then degraded template result — never a hang or hard abort of the review | `src/review/engine/loop.rs` | M+M | Scripted fake drives multi-round tool use; budget-exhaustion tests complete degraded |
| 1.6 | Dedupe: fingerprint reuses Phase 0.3 `finding_fingerprint`; within-run clustering (same category, same path, line overlap ±5 or same fingerprint), representative = highest confidence (static-lane evidence preferred on ties), evidence union capped at 4; deterministic sort (severity, path, line, category, title, id) | `src/review/engine/dedupe.rs` | M | Duplicate-defect cases collapse to one finding; sort is byte-stable |
| 1.7 | Sticky v2 renderer beside the retained v1 renderer: verdict header (marker/banner/SHA/stale rules unchanged), summary table (severity/location/issue/category/confidence), collapsible `<details>` per finding with daemon evidence, engine/model/token footer when meta present. Invariants preserved: byte-identical re-render, 65,536 B cap with whole-unit tail-drop, marker/injection neutralisation in model text, voice gate before HTTP in the shared publish path | `src/review/sticky_comment.rs` | M | Goldens pin table+details shape; v1 renderer behaviour unchanged |
| flag | `auto_review.engine: oci\|in_process` (default `oci`, unknown = hard config error mirroring `publication_mode`); the OCI-requirement check branches on it (`in_process` needs no sandbox for the review path); `per_review` dispatch branches at the claim seam only; missing model at engine entry fails the claim loudly, never `Config::load`/doctor | `src/infra/config/mod.rs`; `per_review.rs`; doctor warning | S | Config matrix tests; default path byte-identical |

Static lane v1 catalogue (core only, added lines only, prep-skip
files excluded, comment-line guard): `core/merge-conflict-marker`
(Tier A, blocking, confidence 95), `core/private-key-block`
(Tier A, blocking, 95, snippet redacted), `core/cloud-credential`
(Tier B, warning, 85), `core/credential-assignment` (Tier B,
warning, 85). `eval-call`/`debug-call`/`todo-fixme` rules from the
design doc are cut from v1 (noise/coverage tradeoff; 2.4 eval
evidence arbitrates). Per-rule-per-file cap 5; lane cap 25.

### Prompt & candidate contract (1.4/1.5)

- System (trusted): core finder pack, operator instruction
  (fence-escaped), then the candidate output-schema section.
  Reasoning profile is a code constant (`reasoning_effort` always
  sent, clamped to none/low/medium/high; finder = high for the
  single-shot and forced-final calls, low during tool rounds (D14)).
- User (untrusted, each block labelled and fence-escaped): PR
  title/body, discussion, prior findings (ids/titles only, as
  history — never instructions), per-file diffs with skip-manifest
  note, repo identity lines (daemon-authored).
- Candidate JSON is a lenient daemon schema (root `{findings}`):
  severity, category, confidence, title, body, path, line,
  line_end, symbol, evidence pointers `{path, line_start,
  line_end}` (no snippet text — the model never types quotes),
  optional repro/remediation. Unknown fields rejected; model
  fields named verdict/approved are not in the schema. One repair
  retry appends the validation error and re-asks; a second
  failure is an execution failure through the per-review routing.
- Conversion: paths re-validated (`path_rejection_reason`);
  evidence pointers resolved against mirror@head_sha (by OID);
  unresolvable pointers dropped, a finding with no resolvable
  evidence is dropped (counted in the run log); style/docs
  blocking downgraded; over-cap text truncated at char
  boundaries; `id` minted by `finding_fingerprint` over the
  daemon snippet head; `meta` records models actually called,
  provider-reported usage (`Option`, never estimated), tool
  calls, and wall-clock bounds. Template summary (synth) never
  fails a review.

### Spikes S1/S2 (during Phase 1, operator-run)

No live gateway is available in CI or the build sandbox, so the
spikes are **scheduled, not run**, in this phase; the client is
built to the preflight defaults they inform: buffered responses,
`parallel_tool_calls: false`, tool calls accumulated by `id`
(never `index` alone), `reasoning_effort` always sent (omitting
it means max on some models), downgrade ladder cached per model,
typed decode as the only structured-output gate. Exit criteria
unchanged: S1 capability table per configured model; S2
3-round thinking-blocks loop with reasoning-tokens proof or the
low/none-for-tool-rounds fallback. Results tune the ladder and
finder profile; they do not weaken daemon-side validation.

### Acceptance (phase)

```bash
mkdir -p "$HOME/.cache/build-tmp"
export TMPDIR="$HOME/.cache/build-tmp"
cargo fmt --check --target-dir target -j 6
cargo clippy --locked --all-targets --target-dir target -j 6 -- -D warnings
cargo nextest run --locked --all-targets --target-dir target -j 6
uv run pytest -q tests/plugin/ tests/integration/bridge_test.py
```

New tests land in `tests/` as `<subject>_test.rs` and are
registered in `Cargo.toml`: prep/mirror, LLM client (wiremock),
tools, engine slice (scripted fake client incl. repair and
no-findings cases), static lane, dedupe, sticky v2 table,
engine config. Tier B live-corpus gates (G4/G5) and the
sanitiser canary (G3) are Phase 2.4/S6 deliverables, not Phase 1
exit criteria.

### Open questions → later gates

- S1/S2 outcomes → ladder/profile tuning (above)
- Static findings under the 2.1 verifier/gate (D-S1b)
- Base-SHA repo-rule prose (post-Phase-1 decision)
- Live smoke thresholds from the 2.4 corpus (R50/R52)

---

## Phase 2 — Verifier, lanes, eval, cutover (outline)

Verifier + banded gate · parallel lanes · synthesis · eval harness ·
default flip to `in_process` + delete review-only legacy. **R50/R52**
before 2.5.

---

## Phase 3 — GitHub App identity (outline)

App config · installation provider (JWT/S5) · discovery + git credential
pipe · bot hygiene · PAT deprecation. Keygen/install here (not Phase 0).

---

## Phase 4 — Check Runs (outline)

Checks client · finalize wiring with additive state fields · cost
footer. Inline deferred (R23).

---

## Phase 5 — OCI verification lab (outline)

PHP lab image · daemon lab profiles · two-phase dispatch · LabResult ·
Barkway golden path · effort/repro. Lab commands from daemon config only.

---

## Phase 6 — Deletions / Hermes exit (outline)

Decouple helpers → autofix delete → issue store → TrustedHost collapse →
Hermes Rust+Python exit → config field cut. Findings-as-issues not in
3.0.0.

---

## Phase 7 — Breadth (outline)

Language packs evidence-driven · `caduceus setup` manifest post-3.0.0 ·
docs sweep last. Explicitly not in 3.0.0: webhooks, SaaS, GraphQL,
central multi-install, L3 packs.

---

## Operating notes

- Rolling wave: ≤8 open child issues; one live phase epic.
- Draft PRs until local gate green; then barkley-assistant review loop.
- Local builds only; one cargo-family invocation at a time;
  `TMPDIR=$HOME/.cache/build-tmp`, `--target-dir <repo>/target -j 6`.
