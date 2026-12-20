# Caduceus 3.0 — living architecture

Status: **Draft** (Phase 0–3 sections Accepted — Phase 3 at its gate,
Jake rulings 2026-12-19 Europe/London; Phases 4–7 are outlines
until their gates). Trunk-based: phases 0–5 merge to `main`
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

## Decision log (R01–R52, R53C, R53D, R54)

Nygard-lite. Status: Accepted unless noted. Supersede; do not rewrite —
exception: rows amended under Jake's 15–16 Dec 2026 rulings (R50/R52; see
Phase 2 §Decision-log amendments) are rewritten in place with the
superseded text quoted.

| ID | Decision | Status | Default / consequences |
|---|---|---|---|
| K1 | App ownership | **Done** | Public, `@jrpbuilds`-owned (Option A); transfer rejected |
| R01/K2 | Branch/release | Accepted | Trunk phases → `main`; no 2.4.0; cutover branch only for breaking tail |
| R02/K3 | GitHub structure | Accepted | Dateless `3.0.0` milestone; phase epics JIT; `size/S\|M\|L`; no board |
| R03/K4 | Architecture baseline | Accepted | Breakdown target via this spec PR |
| R04 | LLM env surface | Accepted | Env-only: `CADUCEUS_LLM_MODEL` required (no silent default), fixed `CADUCEUS_LLM_API_KEY`, optional `BASE_URL`, optional verifier override; no synth override v1; never YAML; extended 2026-12-19 (#779): `doctor --config-check` warns when the resolved verifier model equals the finder model (incl. via this fallback; in_process engine only), advisory only |
| R05 | Reasoning knob | Accepted | No user effort env; per-stage profiles in code; operator budget ceiling only |
| R06 | Config renames/fates | Accepted | `auto_review`→`review` (drop `enabled`), `worker_timeout`→`run_timeout`, `max_retries_per_issue`→`max_attempts_per_review`, `worker_instruction`→`review.instruction`, keep `publication_mode` |
| R07 | Auth seam | Accepted | Seam-forward trait; v1 single App with per-owner installation resolution (multi-installation capable; optional pinned `installation_id`) — **amended at Phase 3 gate (Jake, 2026-12-19 Europe/London)** to match shipped behaviour and K1 (two orgs, separate installations); central/hosted multi-install stays out (R49) |
| R08 | State backend | Deferred (Phase 4) | Prefer SQLite-only writes + one-time JSON import; confirm live backend before change |
| R09 | Additive state fields | Deferred (Phase 4) | Nullable `check_run_id` + reserved `review_id` via `#[serde(default)]` |
| R10 | Mirror-backed tools | Accepted | Engine tools read mirror@head; no review worktree on engine path |
| R11 | LLM transport | Accepted | Chat Completions only, buffered; tool-less model ⇒ loud doctor fail |
| R12 | Structured output | Accepted | Always validate daemon-side; request json_schema where supported |
| R13 | LLM retry | Accepted | ×3 on 429/502/503/504 honouring `Retry-After`; request timeout ≠ run deadline |
| R14 | Engine flag | Accepted | `review.engine` default `oci` until cutover — **amended 2026-12-20: cutover flipped the default to `in_process`; explicit `oci` stays permanently selectable (rollback)** |
| R15 | Prep chunking | Accepted | Per-file; >256 KiB diff file skipped; skip manifest in Phase 1 spec |
| R16 | Budgets | Accepted | Product constants (12 rounds / 40 calls / 1 MiB…); degrade on exhaustion — **amended 2026-12-19: no-progress detector bounds recorded**. Per action+observation pair (tool,args signature + observation digest): zero-growth occurrence cap 4, lifetime occurrence cap 8; consecutive zero-growth strike limit 2 (stall nudge at strike 1); evidence-stagnation break after 6 consecutive rounds with no evidence growth (`src/review/engine/loop.rs` `PAIR_OCCURRENCE_LIMIT`/`PAIR_LIFETIME_LIMIT`/`NO_PROGRESS_STRIKE_LIMIT`/`EVIDENCE_STAGNATION_LIMIT`; #620, #639). Bucket round/call/token walls remain per-bucket product constants in the same module |
| R17 | Operator ceiling | Accepted | Optional token ceiling; no $ enforcement v1 — **amended 2026-12-19: dollar enforcement shipped**. Optional `auto_review.usd_ceiling` (decimal dollars in config, converted to micro-USD internally; per-model `usd_rates` required while set) stops the run pre-gate and pre-synth (`src/review/engine/mod.rs` `usd_ceiling_pre_gate`, `usd_ceiling_fired`; landed `62f9a37` + `1fa79e9`, 2026-12-18); unset = no USD enforcement. The *token* ceiling is allocated across finder lanes by the shared token pool: cap = min(token ceiling − verifier minimum, effective wall × lanes), per-lane floor min(wall/4, cap/lanes) borrowable by its owner (`loop.rs` `pool_cap_tokens`/`FinderPool`; #633, #635); a USD ceiling enters that arithmetic only indirectly, by clamping the effective wall the cap and floors size from (`lane_usd_cap`). Earlier no-$ wording is history |
| R18 | v1→v2 history | Accepted | In-memory migrate; `category: Other`, confidence 70 + `legacy`; never rewrite blobs |
| R19 | Synthesis | Accepted | Template synth v1; LLM synth later with fallback |
| R20 | Finder lanes | Accepted | 3 lanes; candidate cap 25/lane |
| R21 | Confidence gate | Accepted | Banded: confirmed ∧ ≥70 persists; 40–69/uncertain → warning; <40/refuted → dropped; final = `min(finder, verifier)`; blocking requires confirmed |
| R22 | Verifier context | Accepted | Per-finding fresh context v1 |
| R23 | Inline PR comments | Accepted | Deferred past 3.0.0 |
| R24 | Presentation | Accepted | Sticky table + Check Run canonical — **amended 2026-12-19**: `publication_mode: update_notify_on_change` hybrid shipped (`e4f3f44`): the sticky comment updates in place and one fresh notify comment is posted only on verdict change (first publication included), exactly once after the sticky publish succeeds. Modes: `update` (default), `new_comment`, `update_notify_on_change` |
| R25 | Check conclusions | Accepted | `failure` iff Fail, `success` iff Pass, `neutral` skipped/superseded; never `REQUEST_CHANGES` |
| R26 | Check lifecycle | Deferred (Phase 4) | State×event table in Phase 4 section |
| R27 | PAT posture | Accepted | Delete YAML `github_token` rung **in Phase 3** (step S3.2b; Jake, 2026-12-19 Europe/London — supersedes "at cutover" and Phase 6 ownership); env→`gh` deprecated with load-time warnings (S3.2a); App-configured ⇒ App-exclusive hard-fail |
| R28 | App key naming | Accepted | Exactly one of PEM env var or key path (both/neither = load error; Jake, 2026-12-19 — supersedes "env wins" precedence); key path refused at load when wider than 0600 (S3.3); never inline; PEM never retained or logged |
| R29 | 401 refresh | Accepted | Refresh-retry-once (Jake, 2026-12-19): GET/PATCH/DELETE (DELETE idempotent) retry once after token refresh (S3.1a); POST only on 401 (S3.1b); mint-endpoint failures take the failure-semantics mint row, not R29 retry; no conditional-GET replay against pre-refresh cache entries |
| R30 | JWT crate | Accepted | `jsonwebtoken` 12 + `rust_crypto` ratified as shipped (Jake, 2026-12-19); RS256 only (iat backdate 60s, exp 540s); **S5 spike struck** — no spike gate remains |
| R31 | Empty `watched_repos` | Accepted | Empty = all repositories enumerated via the App-credentialed installations listing (JWT-authenticated `/app/installations` pagination, budget-guarded — enumeration, distinct from per-owner resolution on the token-mint path); non-empty configured list wins — **ratified as shipped (Jake, 2026-12-19)** |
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
| R45 | Dead sandbox resolver | Deferred (Phase 5.3) — superseded by Phase 2.5 D5 | Delete `resolve_review_sandbox` during lab spec work |
| R46 | Packs | Accepted | Core + PHP/Laravel in 3.0.0; rest evidence-driven |
| R47 | Manifest `setup` | Accepted | Post-3.0.0; interim = manual App registration |
| R48 | Reference image | Deferred | Keep cert probes decoupled from bridge; delete result-writing scripts |
| R49 | Non-goals lock | Accepted | Out of 3.0.0: webhooks, hosted/SaaS, GraphQL, central multi-install, L3 packs, egress allowlist, shared cache, $ enforcement — **amended 2026-12-19**: "$ enforcement" removed from this lock (shipped under R17 as amended, `62f9a37` + `1fa79e9`); the rest of the lock stands |
| R50 | Eval corpus | Deferred (Phase 2.4) | Corpus + eval harness required for calibration (2.4) and the R20/R21 sign-off; no longer gates the 2.5 flip (superseded in part by Jake's 15 Dec 2026 ruling — see Phase 2 §Decision-log amendments). Jake settles disputed *security* labels; the writer labels the rest; corpus sourced from caduceus local history + synthetics only, no private-org data (Jake, 16 Dec 2026). Earlier R50 text ("Before 2.5 flip") is history. |
| R51 | Cost display | Accepted in part (sticky footer shipped; check-run half Phase 4; reconciled 2026-12-19) | Tokens + tool calls + wall time + models in check/sticky footer — **reconciled 2026-12-19**: the sticky Spend & tokens footer shipped (#723, `6fa55c3`) behind `auto_review.show_spend` (default off), as the Phase 2.4 footer text already describes; no Check Run path renders cost figures yet — that half remains Phase 4 work. Earlier "Deferred (Phase 4)" status is history |
| R52 | Parity/rollback | Superseded (Jake, 15 Dec 2026 22:20 + 22:54 Europe/London) | Flip-when-ready: the written P/R bars **and** the trial-repo e2e + snapshot/rollback-rehearsal mechanics are waived as gates. Retained as flip-record contents (Phase 2 §2.5): build state, Jake's dated flip decision, rollback-trigger signal, sticky-supersession wording. Earlier R52 text ("Written criteria before default flip") is history. |
| R53C | Sandboxed native engine (Option C) | **Accepted direction (Jake, 2026-12-18 12:23 Europe/London — J1/J3 decided); J2 ticked 2026-12-20 (Jake): derive-and-strike (below); proposed pins J4–J7 pending tick** | Native V3 engine runs **inside** OCI as a third engine (proposed token `oci_in_process`, J2 ticked 2026-12-20: derive-and-strike — selection derives from `oci` + declared `sandbox.model` + worker key, no distinct token; implementation queued to Silas after #764; tick record #728 comment 7881884599): host keeps discovery/GitHub/mirror/prep/capture/finalize; container runs only the engine entrypoint over RO PrepBundle + RO mirror mount, emits one versioned result+capture envelope via `/output`; GitHub token never enters (assembly unchanged + cert assertion). Drivers: reproducible pinned environment every run; tooling shipped in-image as features grow; full agent containment with network disabled or endpoint-only egress neutralising prompt-injection host impact; no functionality loss. Credentials/egress: LLM key brokered host-side (unix-socket proxy preferred, gateway sidecar fallback; env-file injection interim-only with loud doctor labeling, never sufficient for any future default adoption) so the profile runs network-disabled or model-endpoint-only — allowlist derived solely from the existing LLM origin (`normalise_origin`). Profile requirements: explicit shipped seccomp profile, tmpfs `noexec,nosuid,nodev`, doctor rootless steering, C-mode Terminal classification for engine-unavailable/missing-image/digest-mismatch. Fallback: refuse, never silent degrade (proposed pin, J4 pending); opt-out = explicit `engine: in_process` (doctor-advised); per-repo override deferred (proposed pin, J7 pending). **Placement (J3, decided): NOT a §2.5 flip gate** — C lands opt-in on trunk ahead of the cutover branch (non-breaking; R01); the §2.5 flip alone rides the cutover and its target (`in_process`) is unchanged by this row; R14 stands until/unless a later default-adoption decision under this row. Sequencing (Jake, 2026-12-18 12:24 Europe/London): dogfood the standard path very thoroughly first; OCI-mode dogfood of the live reviewer is a deliberate later stage, begun only when the OCI build is at a good point — after the standard path is proven (consistent with J3). No active users: a breaking 3.0 restart and a rewritten/optimised new OCI engine image are both acceptable; the engine image is greenfield, not compatibility-bound. Dogfood bake on rootful Docker accepted with Podman-rootless follow-up (proposed pin, J5 pending). D-fate rescoped: **D5 landed early (`fd48cac` — resolvers deleted pre-cutover; R45 closed thereby)**; D1/D3/D6 rescoped (generalized tail, PR-arm repurposing, mount-enforced RO for C); D2/D4/D7 survive while legacy `oci` is selectable — harness-engine removal is a separate post-bake item (proposed pin, J6 pending). Host-resolved token ceiling (`auto_review.token_ceiling`, §2.5 paragraph below) travels in the bundle header; broker/probe expectations use post-#616 retry semantics. Evidence: Project-store OCI lock-in doc 2026-12-18. |
| R53D | Repo rules reading | **Deferred (Phase 7, sunset)** | Base-SHA repo-rule prose (`.caduceus/REVIEW.md` / `REVIEW.md` / `.cursor/BUGBOT.md` / `BUGBOT.md`, first match wins, ≤8 KiB) may enter PrepBundle as fenced untrusted context read at the merge-base, never at head; it may inform findings but never selects packs, tools, budgets, or rules, and never overrides system/pack/operator instruction. **Sunset:** the Phase 7 gate must produce a corpus case where base-SHA rules correctly change a finding (evidence as defined in #784's deciding round); if no such case exists by the Phase 7 gate, this row flips itself to **Dropped** by its own terms — no new issue, no re-litigation. Until then the Phase 1 deferral stands. Head-sourced rules reading is permanently rejected (attacker-controlled instruction). |
| R54 | Budget preset | Accepted (recorded 2026-12-19) | `auto_review.budget_preset`: `recommended` (default) \| `frugal` \| `expert`, landed `7a23a4f` (2026-12-18). Scales the diff-derived bucket walls and the default token ceiling per preset (frugal halves the ceiling default); `expert` alone honours `auto_review.limits` field-by-field; unknown value is a hard config error. Echoed in capture (`budget_preset`, #737); the exhaustive `as_str` (`src/infra/config/mod.rs:727`) exists so no variant rides "an unrecorded echo". No prior row recorded the preset — this row closes that gap |

---

## Target architecture (corrected)

```
host daemon (one-shot tick, cron-invoked — unchanged model)
  ├─ discovery (poll, head-SHA identity, CI gate)          [kept]
  ├─ prep: mirror-backed changed files, per-file diffs,
  │        discussion, prior findings, repo rules          [new]
  ├─ engine (in-process or binary OCI worker — same engine):
  │    finder lanes → dedupe → verifier + gate → synthesis [new]
  ├─ lab (OCI, when profiled): setup (network) →
  │    test (offline) → optional repro@base                [extended]
  └─ publish: sticky table + Check Run (bot identity)      [extended]
```

Sequencing: **decouple → narrow → delete-last.** The harness OCI
executor is succeeded by the first-class binary OCI worker (same
engine in-container; container = containment, not a feature tier);
`engine: oci|in_process` selects containment, not capability,
until cutover flips the default. No permanent legacy OCI mode.
Autofix leaves the product; Hermes leaves the repo at Phase 6 (adapter
optional later). Review-only.

**OCI declarative model fields (slice 1, #710).** `sandbox.model`,
`sandbox.base_url`, and `sandbox.verifier_model` are optional
stanza fields. When declared, the daemon emits them from config
(never inherited env) as conditional keys `CADUCEUS_SANDBOX_MODEL`,
`CADUCEUS_SANDBOX_BASE_URL`, and `CADUCEUS_SANDBOX_VERIFIER_MODEL`
beside the always-emitted canonical set; undeclared ⇒ the worker
env is byte-identical to the canonical contract. Resolved
verifier = declared `verifier_model`, else `model`
(resolution-side only; an undeclared verifier emits no key). The
three conditional names are reserved in `sandbox.pass_env`. The
worker LLM key rides the same-name `pass_env` leg as
`CADUCEUS_WORKER_LLM_API_KEY`; the host key
`CADUCEUS_LLM_API_KEY` stays exact+prefix denied with no
carve-out, and a worker key equal to the host key is refused at
load (hard refusal; neither value is printed). `sandbox.image`
stays digest-only (`name@sha256:<64hex>`); a tag form is a load
error. **Redaction-secret placement (C1 ruling):
omit-and-disclose.** The engine redaction secret never enters
the container (env or envelope); tool-result redaction stays
host-side in OCI mode — a disclosed parity delta from
`in_process`, pinned by a parity test in slice 2 (#711).
Rationale: the secret is the string whose occurrences are
scrubbed; placing it under egress would defeat redaction
everywhere, while omission bounds the delta to tool results in
OCI runs reaching the operator's own endpoint.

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

Phases 3–7 outlined below; elaborate one phase ahead at each gate.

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
it and deletes nothing. (Gloss: "legacy OCI/OpenCode path" names
the harness executor, since succeeded by the first-class binary
OCI worker — Target architecture.)

### Non-goals (Phase 1)

- Verifier lane, banded confidence gate, parallel finder lanes, LLM
  synthesis (all Phase 2; `verifier: null`, template summary here)
- GitHub App auth (Phase 3), Check Runs (Phase 4), OCI lab (Phase 5)
- Default flip to `in_process` and legacy-path deletion (Phase 2.5;
  legacy-path = harness executor — gloss per Target architecture)
- Config block rename `auto_review:` → `review:` and load-time
  enforcement of the 3.0 migration tables (Phase 6; the doctor
  prescan stays preview-only). The engine key therefore lands under
  the shipped block name as `auto_review.engine` (interim name;
  R06/R14 rename deferred to the Phase 6 config cut)
- Reading `.caduceus/REVIEW.md` / `.cursor/BUGBOT.md` repo-rule
  prose — **not read in Phase 1 at all** (decision below)
- Live-corpus eval and threshold calibration (Phase 2.4)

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
- **B1 amendment — all-pattern egress is universal (19 Dec
  2026, #775).** The B1 extended credential-pattern set applies
  at every model-facing serving site, not only snippet minting,
  search, and file_diff: `read_file` output, finder-prompt
  sections (`untrusted_block`, incl. prep diffs), and
  `list_files` paths are pattern-redacted before egress. The
  §7.4 Phase-1 scrub+exact-value composition remains as the
  first layers only; because pattern redaction is
  secret-independent it also covers OCI runs under C1
  (redaction secret absent in-container, so the value layer
  no-ops there). Canary-pinned per path in
  tests/review/engine_tools_test.rs and engine_slice_test.rs.

### Budgets (product constants in code, R15/R16)

| Bound | Value |
|---|---|
| Per-file diff included in prep | ≤256 KiB; larger → skip manifest `{path, reason, bytes}`, run continues |
| Files included in prep | ≤200 changed files; overflow → skip manifest (`too_many_files`) |
| Raw changed files named in prep (B14) | ≤1000 names enumerated; beyond → `too_many_files` manifest entries without loading diffs |
| Total diff bytes loaded in prep (B14) | ≤64 MiB cumulative; beyond → remaining files skipped (`oversized_diff`) without loading |
| Engine prompt total | ≤2 MiB (`MAX_PROMPT_BYTES` ceiling); per-file diff sections drop from the tail with a daemon-authored note |
| PR body / discussion in prompt | ≤64 KiB each (discussion tail-sampled, most recent kept) |
| `read_file` tool result | ≤64 KiB and ≤400 served lines per call |
| `search` tool result | ≤100 hits |
| Tool loop | ≤12 rounds, ≤40 calls, ≤1 MiB tool-result bytes, wall-clock deadline + cancellation token |
| LLM response body | ≤2 MiB buffered; oversized → scrubbed error, no partial parse |
| Retry | 3 retries after the first attempt (≤4 sends) on 429/500/502/503/504 honouring `Retry-After` seconds (capped 60 s; HTTP-date form ignored → backoff); never on 400/401/404. Schema-downgrade resends are bounded by the ladder (≤3 extra sends). Not-configured (status 0), 400/401/404, and oversized-body (413) are terminal |
| Candidate findings | ≤25 per run (R20) |

Skip reasons (prep-owned, one classification shared by the LLM
and static lanes): `oversized_diff`, `lockfile`, `generated`,
`vendor`, `secret_file`, `binary`, `too_many_files`. Generated =
`// Code generated … DO NOT EDIT` marker in the diff head,
minified/map suffixes (`.min.js`, `.min.css`, `.map`), or the
byte-pinned seed-corpus fixture tree
(`tests/eval/fixtures/seed-corpus/**`, #754 — generator output;
the generator and its pins stay examinable); vendor =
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
| 1.6 | Dedupe: fingerprint reuses Phase 0.3 `finding_fingerprint`; within-run clustering (same category, same path, line overlap ±5 or same fingerprint), representative = highest confidence (static-lane evidence preferred on ties), evidence union capped at 4 (non-exempt representatives only — exempt rows keep only their own evidence and take no member remediation/repro fallback, per D7-7(ii)); deterministic sort (severity, path, line, category, title, id) | `src/review/engine/dedupe.rs` | M | Duplicate-defect cases collapse to one finding; sort is byte-stable |
| 1.7 | Sticky v2 renderer beside the retained v1 renderer: verdict header (marker/banner/SHA/stale rules unchanged), summary table (severity/location/issue/category/confidence), collapsible `<details>` per finding with daemon evidence, engine/model/token footer when meta present. Invariants preserved: byte-identical re-render, 65,536 B cap with whole-unit tail-drop, marker/injection neutralisation in model text, voice gate before HTTP in the shared publish path | `src/review/sticky_comment.rs` | M | Goldens pin table+details shape; v1 renderer behaviour unchanged |
| flag | `auto_review.engine: oci\|in_process` (default `in_process` since the §2.5 flip, unknown = hard config error mirroring `publication_mode`; explicit `oci` stays permanently selectable as rollback); the OCI-requirement check branches on it (`in_process` needs no sandbox for the review path); `per_review` dispatch branches at the claim seam only; missing model at engine entry fails the claim loudly, never `Config::load`/doctor | `src/infra/config/mod.rs`; `per_review.rs`; doctor warning | S | Config matrix tests; default path byte-identical pre-flip |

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
  sent, clamped to none/low/medium/high; finder = none for the
  single-shot and forced-final strict-emission calls — thinking-on
  corrupts strict-JSON values on the DeepSeek family — low during
  tool rounds (D14 as amended)).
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
  evidence is dropped (counted in the run log); `style`/`docs`/`tests`/`other` (capped-category) blocking
  downgraded to `warning` — see the Severity rubric lock
  (v1); over-cap text truncated at char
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

## Phase 2 — Verifier, lanes, eval, cutover

Status: **Accepted** (Phase 2 gate; rubric lock gate below governs the
2.1 merge). Goals: the in-process engine verifies its own findings
before they can block, runs three finder lanes in parallel, summarises
only gated findings, and becomes the default review engine — with
quality measurable on a pinned local corpus before the final band
numbers are signed. Sequencing: decouple → narrow → delete-last,
trunk-based into `main` (R01); legacy OCI review path stays behind
`auto_review.engine` (default `in_process` since the §2.5 flip,
R14; explicit `oci` remains the permanent rollback) (legacy =
harness executor; binary OCI worker succeeds it — Target
architecture).

### Non-goals (Phase 2)

- GitHub App identity (Phase 3), Check Runs presentation (Phase 4),
  OCI verification lab (Phase 5) — including any lab→gate wiring
- Autofix deletion, TrustedHost collapse, Hermes exit, config renames
  (`auto_review:` → `review:`) — all Phase 6
- Language packs beyond core (Phase 7, evidence-driven)
- Per-category gate bands in v1 (global constants; sweep-reported later)
- Verifier tool-loop shape in 2.1 — **not permitted**; it requires a
  separate security design before building (credential-redacted tool
  results, reads restricted to cited path + changed files, typed
  tool rejection); S2 `SAFE` alone never licenses it
- Any in-place incompatible edit of schema v2 (schema discipline below)

### Frozen facts (from Phase 1, verified at the merged Phase 1 head)

- Engine behind `auto_review.engine: oci|in_process` (default `oci`);
  Phase 1 rows are gate-off (`verifier: null`) and labelled exactly
  "Provisional: no verifier yet" (B7). No verifier, gate, or token
  ceiling exists in code; `verifier_model`/`synth_model` are
  hard-coded `None`; `CandidateCapture` is in-memory only (B8 seam).
- Schema v2: `deny_unknown_fields` throughout, `legacy` the only
  serde-defaulted field, validator hard-rejects `schema_version != 2`;
  history loader opaque-accepts unknown versions; finalizer branches
  on a literal `== Some(2)` peek. Native v2 population is near-zero
  (flag defaults to `oci`) — the cheap moment for one bump.
- LLM config is env-only (R04): `CADUCEUS_LLM_MODEL` required at
  engine entry, `CADUCEUS_LLM_BASE_URL` with no silent default (B10),
  `CADUCEUS_LLM_API_KEY`, optional `CADUCEUS_LLM_MODEL_VERIFIER`.
  A *present* model/verifier value is shape-checked at load (#528):
  interior whitespace or control characters (values are trimmed
  first), or a length over 256 characters, fail the load naming
  the field; unset or blank stays legal at load and is enforced
  at engine entry.
  Ladder is per-process; FAIL-DROP blindness accepted for Phase 1 (B4).
- Matcher shipped test-side (`tests/review/engine_eval_test.rs`) with
  defects fixed by §2.4 below (never reproduced verbatim); corpus home
  locked at `~/.local/share/caduceus/eval-corpus/` (XDG); corpus
  sourced from caduceus local history + synthetics only — a private
  smoke test (Jake, 16 Dec 2026), no private-org data.

### Decision-log amendments (apply in the spec PR)

> | R50 | Eval corpus | Deferred (Phase 2.4) | Corpus + eval harness required for calibration (2.4) and the R20/R21 sign-off; no longer gates the 2.5 flip (superseded in part by Jake's 15 Dec 2026 ruling below). Jake settles disputed *security* labels; the writer labels the rest; corpus sourced from caduceus local history + synthetics only, no private-org data (Jake, 16 Dec 2026). |
> | R52 | Parity/rollback | **Superseded (Jake, 15 Dec 2026 22:20 + 22:54 Europe/London)** | Flip-when-ready: the written P/R bars **and** the trial-repo e2e + snapshot/rollback-rehearsal mechanics are waived as gates. Retained as flip-record contents (Phase 2 §2.5): build state, Jake's dated flip decision, rollback-trigger signal, sticky-supersession wording. Earlier R52 text ("Written criteria before default flip") is history. |

**19 Dec 2026 22:51 Europe/London (Jake):** no test-churn gateway spend
for evidence/calibration runs — Stage 2 Unit A (verifier-on-gold) vetoed
before any calls ($0 spent); Unit B fresh-engine and #740 live paired
runs not authorised; zero-spend corpus freeze + zero-spend sensitivity
rescore over accrued live captures is the analysis path. R50/R52 waiver
stands; §2.4/§1.9 sign-off still owed; 70/40 remain uncalibrated priors —
this records execution-spend policy and evidence source, not gate
satisfaction (full text §2.4; #563 comment 7876165785).

**20 Dec 2026 (Jake): Phase 2 closes now** on dogfood evidence. The
70/40 bands are recorded as accepted priors (R52-style ruling).
§1.9 sign-off debt stays **open on #563** — this does not mark §1.9
satisfied; flip-vs-sign ordering stands as recorded (flip recording
approved 2026-12-19 ahead of sign-off; sign-off remains owed).

**20 Dec 2026 (Jake): leg-weight counting stays reporting-only** on
pooled evidence (33 schema-13 captures, pooled h in band). No
paired-replay spend authorised. #739 (S1→S3 enforcement) stays open
as future work.

Schema discipline (Jake, 15 Dec 2026 22:54 `bump_or_additive`): a new
schema version with migration, or additive serde defaults —
**NOT in-place v2 edits**. No field of schema v2 is renamed, removed, or
retyped, ever.

### Enablers (land with or before their consumers)

| Enabler | What | Acceptance |
|---|---|---|
| Schema v3 bump (one atomic PR) | `REVIEW_SCHEMA_VERSION_V3 = 3`, distinct V3 types, `migrate_v2_to_v3` in `parse_review_result_any` (v1 chain preserves `migrated_from=Some(1)`), finalizer peek generalised in the same PR (v1 arm untouched), history `==3` branch, CLI v3 arm, single canonical V3 renderer (V2 renderer retires here; v1 renderer stays). Wire adds — `RunMetaV3`: `rubric_version: Option<u32>` (None=unstamped, `Some(0)` rejected; first emission only from the 2.1 gate PR), `gate_ran: bool`, `lane_failures: Vec<LaneFailureRecord>` (`lane ≤64 B` non-empty, `class ≤32 B` non-empty — writers emit only `terminal\|infrastructure\|worker`, `message ≤512 B` non-empty (writers drop — never empty-scrub — a lane-failure message), ≤8 entries; scrub = name-scrub + registered values + credential-pattern/PEM-body redactor, char-truncated), `degraded_reason: Option<String>` ≤512 B (same scrub), `usage_calls_total` + `usage_prompt_n`/`usage_completion_n`/`usage_total_n: u32` (each n ≤ total; unit = `complete()` responses). `FindingV3`: `finder_confidence`, `proposed_severity`, `gate: Option<GateStratum{Gated,GateOff,StaticExempt,VerifierError}>`; `verifier: Option<VerifierOutcomeV3>` where `VerifierOutcomeV3` = v2 outcome + **required** `category_agrees: bool` (migration from v2 sets `true`; `false ⇒ severity != Blocking`). Wire `verdict` kept + checked (`derive_verdict_v3`). Validator coherence: Gated⇒verifier present ∧ verdict ≠ Refuted ∧ confidence ≥40; GateOff/StaticExempt/VerifierError⇒verifier absent (StaticExempt also `static:` prefix; VerifierError also severity≠Blocking). Lane/cap tuple single-sourced here: **(lane count 3, merged cap 100, `MAX_FINDINGS` 100)**. Rubric strata inferred at read, never stored: `legacy=true`⇒legacy, else migrated-from-v1 (`migrated_from=Some(1)`)⇒legacy; else `None`⇒v0-equivalent (`engine_version` is provenance only, never a stratum input); `Some(n)`⇒v_n. Dropped rows, verifier-error class, per-stage usage, reasoning tokens: capture/probe only, never wire. | T1–T24 matrix (`tests/review/review_schema_v3_test.rs`); blob text immutable; rollback posture pinned (v3 opaque-degraded under old binary, never corrupt) |
| #507 decode isolation (before 2.1) | Strict root decode → per-item decode with `deny_unknown_fields` retained per item; per-item faults = counted `invalid_candidate` drops; mixed docs publish first-pass and never consume the repair retry; all-malformed rides the existing all-dropped path (one repair retry, then the existing Ok/incomplete outcome); both finder call sites identical | #507 acceptance criteria verbatim; repair-count pins separate from verifier pins |
| Persisted capture artefact | Versioned per-run record (own `capture_schema_version`) at `<state_dir>/capture/` (dir 0700), files `run-<ulid>.json` 0600 via `atomic_write_0600`, retention bounded in the run-artifact prune class: **30 days** (`run_retention_days`, shared with run artifacts; days are the bound, no separate count cap), never indefinite (A2 m-R2 pin), snapshot-excluded, write-failure fail-soft (warn, blob alone carries the run). Engine returns `(ReviewResult, CaptureRecord)` internally. Fields: identity, provenance incl. cluster members + `static_tier`, pre-gate fields, verifier outcome/error/shape/effort/tier/attempts/sends, `category_agrees`, gate mode/decision/reason, `final_confidence: Option<u8>` (`None` on error rows), `suspect_decode_failures`, `truncated_clusters {count, reason: "dedupe_cap_100"}`, stamps (`rubric_version`, `engine_version`). Dropped rows retained in full (no body text); downgrades reconstructible. #505 seams: `Services.llm` closed as `EngineInputs` threading (no `Services` field in Phase 2); `FailedChatClient`/`ToolOutcome::Rejected`/per-claim ladder reset explicitly deferred (any tool-loop build needs typed rejection first) | Capture→gate→blob identity pin; store mode/retention/snapshot pins |
| Capabilities #503 + probe #504 | `<state_dir>/llm-capabilities.json` via `atomic_write_0600` (`create_new` + 0600 + `O_NOFOLLOW` + ULID suffix; mode-parameter on shared `atomic_write` forbidden), key `sha256(origin‖model‖ladder_version‖key_fingerprint)` (truncated hash of resolved key, present-only sentinel; stored nowhere else), no TTL, probe-authoritative + live-lower-only, load size-capped (oversize⇒empty cache), excluded from snapshots/migrations/prune (snapshot copy set = config + `state.db`(+WAL) only; destination 0700/0600; deletion date recorded). `doctor --llm-probe` (`in_process` only; `--record-thinking <safe\|needs_preservation\|silent_off\|incompatible\|n_a_thinking>` deposits the S2 `thinking` verdict through the same atomic path — hand-edits read as `unprobed`); attempts counted at transport (`send_once` counter), cap 24/model on sends, fresh client per tier; v1 matrix P1a walk-down/P3.1/P3.2/high-acceptance, typed-decode judged; doctor output prints scheme+host+port only; `doctor --config-check` prints a one-line cleartext-HTTP advisory when the base URL scheme is `http` and an API key is configured (A1 condition (b), spec-PR pin: adopted advisory, not a recorded residual). Exits: 0 usable (higher-tier FAIL-DROP warned, diagnostic `fail_drop`); 1 tools unusable / serving-tier FAIL-DROP / unreachable (no row) / 401 / record-write failure; 2 config fault (diagnostic-labelled, no row, zero sends). Live typed-decode failure surviving repair against a strict-pass row increments capture `suspect_decode_failures`; second distinct run lowers `live_level` by one (lower-only channel) | #503 + #504 acceptance; wiremock cases 1–19 (2a/2b split, 7 closed no-row, 9 split per fault, retry/effort-400/usage-absent/two-model/`parallel_tool_calls:false`/text-tier pins); tick-entry seeding case; coalescing + concurrent-writer + 0600-after-rename pins; `docs/cli.md` exit table updated |

### Severity rubric lock (v1) — gate for 2.1

Rubric v1 (per-category ceilings: correctness/security blocking on
their proof burdens — proxied by verifier-on-cited-lines **plus
`category_agrees`**; performance blocking only on in-diff unbounded
work; api_compat blocking on the contract change itself; **tests,
docs, style, other capped at Warning** — style/docs shipped, tests/
other land pre-gate with 2.1) is normative with worked
examples/counterexamples in the wave-1 rubric design; pack v1 prose,
first `rubric_version` emission, stage-2 v1 caps, and pins G1–G21
land in the 2.1 change-set family. Gate semantics (drop-first,
first match wins): legacy-excluded / static-exempt / gate-off
identity; verifier-error ⇒ persist capped at Warning, capture
`final=None`, persisted confidence = finder value marked non-final
by stratum `VerifierError`; refuted ⇒ drop; `final<40` ⇒ drop (all
verdicts incl. Uncertain); Uncertain (≥40) ⇒ capped; Confirmed
40–69 ⇒ capped; Confirmed ≥70 ∧ evidence ⇒ unchanged (only
blocking path); Confirmed ≥70 ∧ no evidence ⇒ Warning
`evidence_missing`; any would-be-persisted row with
`category_agrees=false` ⇒ capped at Warning (`category_mismatch`).
Evidence `E ⟺ representative evidence_resolved ∧ union non-empty`
(any mismatch ⇒ `¬E`). Bands are global parameters (production
70/40), `final = min(finder, verifier)`, category-independent
inside banding; the gate consumes *effective* (post-stage-2)
severity, superseding boundary §4's "proposed severity" wording.
Suggestion is never promoted (§4(a) closed by the cap rule).
Static rows: ceilings apply by category; exempt-all is the build
default (`StaticExempt` stratum) pending the D-S1b decision record
(writer + security review, before 2.1 merge — flip to Tier-B-only
or verify-all remains a one-row change); Tier-A cluster members
take representative priority and are exempt, exempt rows take no
dedupe member `repro`/`remediation` fallback; the
`merge-conflict-marker` rule gets a docs/test-snapshot path guard
(PEM header stays absolute) and both Tier-A rules carry a recorded
per-rule precision trigger (owner: coordinator, priced at sweep).

> **Rubric lock gate (2.1).** No verifier/gate (2.1) code merges to
> `main` until (1) this rubric section is marked Accepted, (2) the
> named adversarial reviewer — who is not the rubric writer — has
> returned PASS with every BLOCK dispositioned in this spec and the
> engine log, (3) Jake's dated sign-off, expressly covering the
> `tests`/`other` warning ceilings and the §4(b) evidence-missing
> fallback to warning, is recorded here, and (4) the per-category
> example matrix (G1–G21) and the `rubric_version` stamp are green
> in `tests/` under the AGENTS gate. Drafting or stacking a 2.1
> branch before the lock is permitted; merging it is not. Gate-off
> and static-exempt rows are exempt from the §2 gate mapping but
> never from version stamping and stratum separation. A post-lock
> rubric change bumps `rubric_version` and re-enters steps (2)–(4)
> before gated rows publish under it.

Lock honesty sentences (ride step 3): forcing a false Block needs
both models fooled, suppressing a true one needs one
`refuted`/`uncertain`; 70/40 are uncalibrated priors, not a security
boundary. Shipped-vs-Accepted window: `tests`/`other` caps bind
only once the 2.1 PR lands; until then Accepted text overstates
shipped enforcement and says so by this dating.

Live shadow datapoints (2026-12-18, store-recorded, same artefact):
runs 1–4 inter-model agreement — 84.6% (44/52), 94.2% (49/52), 75.0%
(corpus n=24), 83.6% (paired n=116, where the artefact notes the 95%
gate as retired) — all FAIL vs the ≥95% pre-registered bar; retained
as failing live datapoints, not evidence for band calibration. The
R50/R52 flip-gate waiver (Jake, 15 Dec 2026) stands as recorded; a
waived gate is not a calibrated band — 70/40 remain uncalibrated
priors until the §2.4 real-corpus sweep and §1.9 sign-off. (Full
record: #563 comments 7875287737 and 7875553798.)

**Execution-spend policy (Jake, 2026-12-19 22:51 Europe/London).**
Evidence/calibration runs on live dogfooding: no test-churn gateway
spend — Stage 2 Unit A (verifier-on-gold) vetoed before any calls
($0 spent); Unit B fresh-engine and #740 live paired runs not
authorised (recorded on #563 comment 7876165785). Corpus freeze
prepared zero-spend (38 cases, hash8 `f36bcee2`, private staging
only, labelling paused at 8/38); zero-spend sensitivity rescore over
already-accrued live captures (now 32 schema-13 captures with
clusters) remains the analysis path. Formal gate status unchanged:
the R50/R52 waiver stands, §2.4/§1.9 sign-off still owed, 70/40
uncalibrated priors — this records execution-spend policy and
evidence source, not gate satisfaction.

**20 Dec 2026 (Jake): Phase 2 closed** on dogfood evidence; 70/40
recorded as accepted priors. §1.9 sign-off debt stays open on #563 —
closure here does not satisfy §1.9 (see §1.9 bullet and the Phase 2
decision-log amendments).

**20 Dec 2026 (Jake): #740 box 3 (live executor) defer-recorded**
under the dogfood ruling (no paid churn); box 4 loses its evidence
path until a future GO.

### Steps

| Step | What | Acceptance |
|---|---|---|
| 2.1 Verifier + banded gate | Single-shot fresh-context verifier per deduped cluster (pack + schema; **blinded**: no severity/confidence anywhere in the request, category only as labelled untrusted claim; finder-grade assembly — per-datum untrusted fences, `heading_safe_path` headings, explicit secret threading, JSON-encoded fields, daemon code/snippets first, claim last ("Claim to disprove:"), excl. remediation/repro and operator instruction; context ±10 lines ≤32 KiB/call through the pinned credential/PEM-body/token redaction set, canary-tested (windowed redaction sees only the window: a snippet beginning inside a PEM body carries no `BEGIN` marker and passes — a recorded limitation; static header-line minting is the backstop) — the same extended set also applies at finder/static snippet minting, not only verifier assembly (A1 condition (a), spec-PR pin); pack pin: instructions/verdict claims in code are data, mitigation claims need code on cited lines; `high` effort). Pure parameterised gate per rubric section above. One repair/finding total, independent budget, no-echo; per-finding isolation. `gate_ran` = gate stage entered (incl. vacuously over an empty set); `verifier_model` = response-reported model of last completed call iff ≥1 completed, else `None`. Residual semantic injection after blinding/redaction is recorded accepted risk | G1–G21 matrix (incl. G18 uncertain@30 dropped, G19 error `final=None`, G20 evidence mismatch, G21 category mismatch); prompt-assembly absence pins; redaction canary; provisional ⟺ `!gate_ran` ∨ ∃ `GateOff`/`VerifierError` stratum (migrated-v1 rows exempt); D-S1b record + rubric-lock gate satisfied before merge |
| 2.2 Parallel lanes (default 3) | Exclusive category partition (`core/correctness`, `core/security`, `core/performance` LaneDefs; trusted focus sections, schema last; off-lane candidates dropped daemon-side counted `off_lane_category`). `join_all` fan-out; **fresh per-run semaphore, permits = lane count (3)** — settled pre-2.2 product constant, non-binding at 3/3, verifier calls do not join it in v1; **scheduler `Pool` reuse forbidden** (self-deadlock at parallelism 1); host bound `worker_parallelism × 3` via outer pool. Per-lane keep-cap 25; merged dedupe cap 100 (tuple (3,100,100) single-sourced in the v3 validator; truncated clusters counted in capture, never silent); one shared absolute deadline. Isolation: Cancelled aborts all; other lane errors isolated carrying usage; degraded≠failed≠skipped; **every lane failed or skipped + static empty ⇒ no publish** (first failure in lane order, else pinned ceiling/deadline error); lane failures in capture (per-lane strata for all lanes) + `RunMetaV3.lane_failures` + summary footer | Lane-isolation/deadlock/cap/deadline/all-skipped pins; byte-stable merged order; truncated-cluster pin (101⇒100+count 1) |
| 2.3 Synthesis | LLM summary over **gated findings only** (titles + verifier tags, ≤32 KiB input; daemon owns every count in the appended footer incl. lane-failure/ceiling lines), after verdict derivation. One tool-less `Low` attempt, primary model; acceptance: non-empty, ≤4096 B, voice-clean, no provisional-marker/fence shapes; triggers F1–F9 → template. Never fails a review (`Cancelled` propagates; all else falls back). `synth_model` = actually-called semantics (stamped iff a call completed, incl. fallback cases; outcome+trigger in capture) | Fake-client trigger matrix; gated-run summary/heading provisional-free per predicate above; AGENTS gate |
| 2.4 Eval harness + calibration | Test-side only, after the capture seam: shared fake-LLM fixture + wiremock shape pins (CI); ignored `live_corpus` over XDG corpus with **matcher fixes** (excluded-match bucket never FP; FN by expected category; lane recall attributed to the W5 partition owner; `disputed-pending` source value; only `gate_decision=persist` rows scored), strict `prep.json` loader, normative metric formulas (blocking precision within-stratum; suppression per-table pinned). S6: no API export, no private-org access — enumeration is over caduceus local history plus synthetics only (private smoke test, Jake 16 Dec 2026), staging 0700 with recorded raw deletion at freeze, enumerated sanitiser composition (gitleaks + credential-pattern/PEM-body redactor + name-scrub + PII/host; allowlist audited, path allowlists for credential rules forbidden, survival = exact demo values), expanded canary gate blocks freeze; private-smoke seed (30–50 PR target; any shortfall vs 30 recorded), mechanical freeze (hash8+label_versions before any scored run), blind batch adjudication (Jake settles disputed security only; coordinator resolves spot-check; 15% uncertain freeze gate), changelog/`label_version`. Sweep over capture (never persisted rows), stamped `(verifier_model, rubric_version, band pair)` — stale across stamps; pre-registered band-pair grid, all pairs reported. Intervals: **PR-cluster bootstrap** (seed from corpus hash8) is the sign-off interval; finding-level Wilson (pinned formula) printed only labelled iid-assumed. Mirror: changed-files replay is **degraded-mode calibration** (labelled everywhere; `mirror-unavailable` counted in every denominator) with a **≥3-case prod-mirror confirmation subset** before sign-off. §1.9: Jake signs band/lane numbers (global v1 unless evidence justifies per-category) in an R20/R21 amendment, numbers labelled selected-on-corpus unless the confirmation subset covers them; constants+packs+tests move in the same PR | `live_corpus` run-ignored only, never CI; rescore reproduces tables with zero LLM calls; PR ordering (sign→flip default) stated in the amendment |
| 2.5 Cutover | Flip `auto_review.engine` default `oci → in_process` on one short cutover branch (flip commit first: enum default + `None` arm + doctor advisory inversion incl. base_url-set egress naming + docs; explicit `oci` stays selectable (harness until its post-bake removal; binary worker thereafter)), then deletions D1–D7 each own commit, tree green between, `rg` callers=0 proof in the PR (patterns incl. env-prefix couplings): D1 harness OCI tail of `run_review_claim` (succeeded by the binary-worker tail; the `oci` engine token survives); D2 bridge review mode (harness executor only — the `oci` token survives via the binary worker; +`fixtures.rs` PR-env lists shrink, both set-equality pins); D3 contract PR arm + `WorkTarget::PullRequest` variant + supervisor flag (+`engine_probe`/`RuntimeFacts.review_worktree_root` die here); D4 `review_prompt.rs` (+audit re-export, posture-catalogue strings); D5 `resolve_review_sandbox*` (R45 superseded here — zero prod callers; **landed early pre-cutover as `fd48cac`** — see R53C); D6 integrity route + `ReviewSourceMutation` (+`audit.rs:158`, `error_classify_test.rs:48`); D7 worktree create path (+`lib.rs:93` re-export; GC sweep retained one release behind an enumerated proof allowlist; `ReviewEngine::Oci` harness-arm removal is the separate post-bake item per R53C — variant survives via binary worker). Phase 6 boundary stays (issue path, TrustedHost, Hermes, renames, v1 reading + v1 renderer/arm, mirror/quarantine, generic OCI machinery) | Flip record completed below; post-flip AGENTS gate green |

D-list governance (R53C, Jake 2026-12-18 12:23 Europe/London —
governs over issue #564's original G6 wording, refreshed
2026-12-19): D5 landed early (`fd48cac`); D1/D3/D6 rescoped
per R53C (generalised tail, PR-arm repurposing,
mount-enforced RO for C); D7's harness-engine
removal is a separate post-bake item, not this cutover's
deletion; Option C (`oci_in_process`) lands opt-in on trunk
ahead of the cutover branch; the flip remains first on the
short cutover branch and its target (`in_process`) is
unchanged. Flagged interaction (scheduling revisit): the binary
worker is the first-class `oci` engine (Target architecture);
whether the separate `oci_in_process` token (R53C pin J2,
pending) is then duplicative is not decided here — revisit J2
when the binary-worker slices are scheduled. Phase 6 boundary
stays.

Token ceiling (wave-1 decision D6; with 2.2/2.3): `auto_review.token_ceiling:
Option<u64>` in the raw layer, resolved to `u64` (absent = 6,000,000
recommended-preset default per the limit-defaults design 2026-12-18,
superseding wave-1 absent=off; `0` rejected at load; **no** fifth
`CADUCEUS_LLM_*` env var — R04). Checked quantity counted **per
response** (total ?? same-response prompt+completion; saturating;
advisory/blind where gateways report nothing — documented at the
config site), never off aggregates. Launch-point checks only (lane
launch / between rounds / pre-gate / between verifier calls /
pre-synth), one forced-final per lane past the ceiling, never
hard-abort, never interrupt `complete()`. Usage display from the
four wire counts (partial ⟺ any field n < total): complete+total →
`{total}`; partial+total → `{total} (partial sum
over reporting calls)`; parts forms carry `(reporting calls only)`
(complete) or per-figure `(n of m)` + partial caption; `usage: None`
→ `—`. Migrated rows (usage present, all counts 0) render the legacy bare forms with no caption and no `(n of m)`, never partial. The footer (#723, Mockup A verdict-first) is a `💰 Spend & tokens` table (Stage · Model · Tokens · Cached, plus a Cost USD column when pooled judged spend or a USD ceiling is present) whose Total row carries the pooled token figure, pooled stamped cached reads, and pooled judged USD, rendered only when `auto_review.show_spend` is set (default off — token/USD figures stay in logs and capture), followed by two compact lines — the cost budget at cents level (`Cost $X / $Y` against the ceiling when configured) and one pooled tokens line (`Input N · Output N · Cached N` from the tracked pooled/stamped figures, untracked segments `—` or omitted, never synthesized) — then one muted provenance line (`Engine … · N tool calls`, plus duration when both stamps exist) that renders either way; stage rows carry per-stage token legs (the stage's
reported total, or `≥`-qualified prompt/completion parts when some reporting
response lacked a total), per-stage cached reads folded from the stage's
captured responses, and per-stage judged USD where recorded — absent
legs render `—`, never zero — with pooled figures still in the Total row. A degraded run renders a marker-alone `[!WARNING]` alert with a bold `Incomplete review:` lead under the header instead of a footer note, and figures stay thousands-grouped. Details blocks carry no thematic-break separators and finding locations link to the reviewed SHA when the repository slug is known. Q4 tokens/PR: headline median/p95 over
complete-reporting runs only; partial = labelled lower-bound
stratum; blind = own row; stage-join aggregate (finder-only vs
all-stage) is a named stratum break.

### Acceptance (phase)

```bash
mkdir -p "$HOME/.cache/build-tmp"
export TMPDIR="$HOME/.cache/build-tmp"
cargo fmt --check
cargo clippy --locked --all-targets --target-dir target -j 6 -- -D warnings
cargo nextest run --locked --all-targets --target-dir target -j 6
uv run pytest -q tests/plugin/ tests/integration/bridge_test.py
```

Plus: rubric-lock gate before the 2.1 merge; schema T1–T24 green in
the schema PR (T17 with capture PR, 2.1); live-corpus eval reproducible from the corpus dir
alone (`live_corpus`, run-ignored only — never in the CI gate).

### Open questions → later gates

- S1/S2 outcomes → ladder starting tiers + `--record-thinking`
  deposit; tool-loop verifier only via its separate security design
- D-S1b record before 2.1 merge; Tier-B revisit on sweep precision
- §1.9 sign-off: final bands, lane tuple, ceiling arming — Jake's
  dated amendment (flip-vs-sign ordering stated) — **20 Dec 2026
  (Jake): Phase 2 closed on dogfood evidence with 70/40 recorded as
  accepted priors (R52-style); §1.9 sign-off debt remains OPEN on
  #563 (not marked satisfied)**
- Error-taxonomy values, conflict-marker guard path classes — writer
  pins at their PRs (capture retention pinned in the Enablers table:
  30 days, `run_retention_days` class)

### 2.5 Flip record
> - Date / flip decision by: 2026-12-19 (Europe/London), Jake —
>   flip recording approved now (scoped)
> - Build state flipped: <cutover head SHA including the #774 fix —
>   recorded at flip>
> - Band/lane sign-off state: unsigned — risk accepted as recorded
>   flip contents under R52 (no §1.9 signature claimed)
> - Rollback trigger: <observable signal per #564 G-list at flip time>
> - Sticky supersession (Phase 3 identity switch): bot posts new
>   stickies; operator PAT stickies orphan visibly; daemon never
>   deletes operator comments.
> - Pre-flip snapshot (prudence, non-gating): <taken/skipped, path>
> - G4-A soak still gates the cutover merge itself; this recording
>   is not conditional on #743 (OCI dogfood flip, separate track).
> - G4-A soak admission (2026-12-20, Jake): admitted on an
>   agent-prepared evidence pack (≥3 real PRs / 48h soak); Jake
>   countersigns the dated flip decision. Admission of the soak ≠
>   cutover merge — the cutover merge itself remains gated on
>   soak-clean + countersign (#564).

At this flip the publishing identity is unchanged (PAT): the first
in-process sticky adopts/PATCHes the existing marker comment in
place. Rollback: config flip to `oci` works permanently — `oci`
is a containment choice (binary worker), not a legacy tier, and
is never deleted; the harness-removal item under R53C (D7 is
rescoped: `ReviewEngine::Oci` survives while the legacy harness
engine is selectable — there is no §2.5 D7 cliff) removes the
harness executor only. After that removal, binary
revert — first drain or quarantine due v3 finalizations (old
finalizer misroutes v3 rows) or accept the wedge with its error
surface named. A config naming `oci_in_process` hard-errors on a
pre-C binary (unknown token): binary rollback past that point
first reverts the token, per R53C. Snapshot (prudence,
non-gating): enumerated copy set config + `state.db` only, exclude
list incl. capabilities/env/capture artefacts, 0700/0600
destination, deletion date recorded — `skipped` valid.

---

## Phase 3 — GitHub App identity

Status: **Accepted** (Phase 3 gate — Jake rulings 2026-12-19
Europe/London; elaborated from the former outline per L165).
Formalise-now (Jake): implementation that landed ahead of this
gate under incident pressure is ratified as the shipped
baseline in Frozen facts; remaining work is cut into the
smallest independently landable slices in Steps, each
single-purpose with its own acceptance pins.

Goal: the daemon fetches and publishes as the `caduceus-review`
GitHub App (K1, L17–19), not as an operator PAT: App config,
installation-scoped credential minting, discovery over the
installation's repositories, per-repo git credentials, PAT
deprecation completed in-phase, and bot hygiene at the
publishing-identity switch. The switch is this phase's last
steps: at the §2.5 engine flip the publishing identity is
still PAT (flip record below); App identity takes over only
in S3.4a/S3.4b, after the flip lands.

### Non-goals (Phase 3)

- Check Runs presentation (Phase 4). The Checks permission is
  granted at install now (Permissions manifest).
- Central/hosted multi-install operation, webhooks (R49, L82).
  Per-owner resolution inside one daemon is in scope (R07 as
  amended).
- The §2.5 engine flip and D1–D7 deletions (Phase 2.5) —
  sequenced before S3.4a–S3.4c, never by this phase.
- A keygen/`setup` command: R47's interim (manual App
  registration) stands through Phase 3.
- Doctor App-state surfaces: out. Transport-level pins are
  the evidence standard (gate below); a doctor pass alone is
  never sufficient evidence for an identity slice.
- Publishing-identity provenance in schema or captures:
  recorded **nowhere** (gate ruling, below).
- Any in-place incompatible edit of review schema v3 (schema
  discipline, §518).

### Frozen facts (verified at the merged head at this gate)

Shipped-vs-Accepted window: the provider/config/discovery/
transport-guard items below shipped ahead of this elaboration
(#684/#685/#690/#693); Accepted text here ratifies them.
Items marked *(pending slice)* are decided here, not yet code.

- App config shipped (`src/infra/config/mod.rs`): `github_app`
  block ⇒ App auth precedence; `app_id` required >0;
  `private_key_path` XOR `private_key_env` — exactly one
  (both/neither = load error; R28 as amended); optional
  `installation_id` pin, absent ⇒ per-owner resolution
  (`GET /repos/{owner}/{repo}/installation`, cached per
  owner). Key never in YAML. *(0600 refusal landed `2775756`, 2026-12-19; pins in `tests/state/token_test.rs`.)*
- Installation provider shipped
  (`src/github/client/app_provider.rs`): RS256 JWT via
  `jsonwebtoken` 12 + `rust_crypto` (R30 ratified; S5 struck);
  pinned parameters: RS256 only, `iat` backdate 60s, `exp`
  540s (within the 10-minute platform cap), per-installation
  token cache to exp−5min; `POST
  /app/installations/{id}/access_tokens`; PEM converted to
  `EncodingKey` at construction, never retained or logged;
  minted tokens registered as secret values; resolution
  ambiguity fails closed — no wrong-installation token is
  ever sent, and under App auth the transport refuses the
  unauthenticated send instead (#690), so the failure
  surfaces rather than silently degrading.
- Discovery shipped (`src/github/poll.rs`): non-empty
  configured `watched_repos` wins; else all repositories
  enumerated through the App-credentialed installations
  listing (JWT-authenticated `/app/installations`
  pagination with budget guard — enumeration, distinct
  from the per-owner `GET /repos/{owner}/{repo}/installation`
  resolution used on the token-mint path); else
  `/user/repos` (PAT path). (R31 ratified; R07 amended.)
- Git credential pipe shipped: App git username
  `x-access-token`; per-repo credentials delivered via token
  file, not inherited fds. Credential attach is hop-0-only
  (Failure semantics).
- R27 hard-fail shipped: provider resolution/construction
  failure under a `github_app` block is a hard `Err` at
  client construction (`auth_from_config(...)?`,
  `client_core.rs`) — the daemon does not start rather than
  tick unauthenticated; the git pipe fails closed on the
  same condition (`54d4216`, `a6a7733`; #685). (Without an
  App block, static-chain failure keeps the pre-App
  warn-and-continue behaviour; doctor surfaces the cause.)
  *(env→`gh` load-time deprecation warning shipped in S3.2a; YAML rung deletion:
  shipped in S3.2b.)*
- Ψ rule (from #693): pagination/credential identity is
  derived from the original request, never from response
  `Link` URL shape; empty identity under App auth is refused
  at transport, never silently anonymous. Residual
  empty-identity hardening remains ticketed (#689).
- Engine default is still `oci` at this gate: the §2.5 flip
  has not landed and `oci_in_process` (R53C Option C) is not
  yet in code. Step sequencing below assumes exactly that.

### Failure semantics (adopted at this gate)

| Failure class | Semantics |
|---|---|
| App config invalid at load | Load error; daemon does not start (shipped) |
| Provider construction fails under `github_app` | **Hard `Err` at client construction — daemon does not start** (never credential-less ticking under App auth; shipped #685 via `auth_from_config(...)?`; git pipe fails closed on the same condition). Transport refusal (#690) covers empty identity at send time (Ψ rule) — a distinct layer |
| Installation resolution ambiguous/failed for a repo | **Per-repo skip, fail-closed**: no header sent for that repo; tick continues for other repos (shipped fail-closed; tick disposition adopted here) |
| Token exchange (mint) fails (incl. 401 at mint, 5xx) | **Warn-and-continue per repo, in budget**: never blocks other repos, never R29-retried at the mint endpoint itself |
| 401 on an authenticated call | Refresh-retry-once: GET/PATCH/DELETE (S3.1a, DELETE idempotent), POST only on 401 (S3.1b); a second 401 surfaces as an error — no loop |
| Empty identity reaches transport (Ψ class) | Refuse the unauthenticated send under App auth; never fall through to a legacy/anonymous path (shipped; #689 residual hardening) |
| Origin gate rejects URL | Refuse (credential-scoping; shipped) |
| Redirect hop ≥1 | **Hop-0-only attach (pinned)**: a same-origin 301 (repo rename) is followed without credentials and surfaces visibly (refusal/failure), never by leaking the token to a new hop target (S3.1a pins hop behaviour) |
| Key file wider than 0600 | Refuse at load (S3.3 landed `2775756`) |

Rule: under App auth, `None` identity never falls through at
any call site — including future `Link`-followers and
credential consumers. Each such site inherits the refusal
and proves it with a transport-level pin (gate below).

### Permissions manifest (adopted at this gate)

Installation is an operator act (K1: public App 6214891,
`@jrpbuilds`-owned; installable on `@jrpbuilds` and
`Barkway-app` as separate installations). R43 (L76): the App
must not request Issues-write. Required set:

| Permission | Level | Needed by |
|---|---|---|
| Metadata | Read | Installation/repository enumeration |
| Contents | Read | Clone/fetch of watched repos (git pipe) |
| Pull requests | Read + write | Discovery; sticky publish/patch |
| Issues | Read only — **never write** (R43) | Conversation reads |
| Checks | Read + write | Granted at install now (Phase 4 presentation; avoids re-consent) |
| Commit statuses | Read-only | Shipped `ci_status` reads it on every head — removal breaks the CI gate; retained (Jake, 2026-12-19, on Otto's flag) |
| Members/organisation | None | — |

**Live-permission record (2026-12-19).** The App's granted set, observed in
`performed_via_github_app` payloads on comments 7874964719 and 7875217173,
includes `issues:write` — the sole divergence from the manifest above (R43:
Issues read-only, never write; `statuses:read` matches the ratified row).
Removal of `issues:write` (and the corresponding R43/manifest amendment)
is **pending Jake's owner action in App settings himself**; until he acts,
the granted set diverges from the manifest above as recorded here. No code
change is required or tracked — explicitly, there is no code issue for
this P3 record.

An under-scoped install must surface through the Failure
semantics table (refusal/warning at tick level) — never as
silent anonymous operation (the #684/#685/#689 incident
class).

### Bot hygiene (adopted definition)

The invariants governing comment authorship across the
PAT→App publishing-identity switch (flip record: "bot posts
new stickies; operator PAT stickies orphan visibly; daemon
never deletes operator comments"):

- **Adoption:** sticky adoption/PATCH targets only comments
  authored by the current publishing identity. Under App
  identity, operator PAT comments are never adopted, edited,
  or deleted.
- **Supersession:** the first bot sticky on a PR is a new
  comment; PAT stickies remain visible as orphans — no
  cleanup pass deletes them.
- **Duplicates:** at most one adoptable sticky per PR per
  identity (convergence of bot-authored duplicates is
  S3.4c, conditional).
- **Rerun trust:** bot-authored comments never count as
  operator rerun triggers (S3.4b).
- **Identity source:** the filter compares against the
  authenticated App's own bot identity, derived from the
  active App credentials — never from comment text. S3.4a
  pins the derivation in its acceptance.
- **No provenance field:** publishing identity is recorded
  nowhere in schema or captures (gate ruling).

### Steps

Smallest independently landable slices, each single-purpose
with its own acceptance pins. Sequencing: S3.1a, S3.2a and
S3.3 are file-disjoint and parallel-safe, and may land
pre-flip; S3.1b follows S3.1a; S3.2b follows S3.2a
(warn-then-delete; same files, sequential); S3.4a–S3.4c land
only after the §2.5 flip. Freeze rule: during the cutover
branch window, no Phase 3 slice touches publish paths
(`pr.rs`, sticky publish — i.e. S3.1b, S3.4a–S3.4c) without
coordinator ruling.

| Step | What | Acceptance |
|---|---|---|
| S3.1a 401 refresh core (GET/PATCH/DELETE) | On 401 from an App-authenticated GET/PATCH/DELETE: invalidate the cached installation token, re-mint, retry **once** (DELETE is idempotent — included in the matrix per Maya fixtures A18a/A18b). The retry never replays a conditional GET against a pre-refresh cache entry (entry invalidated on 401). Redirect hops receive no credentials (hop-0-only pin). Mechanism and interception are one slice — invalidate-without-retry churns, retry-without-invalidate loops on a stale token; neither half lands alone | Transport-level wiremock pins: 401→refresh→200 for GET, PATCH and DELETE; second 401 surfaces error (no loop); conditional-request replay pin; hop-1 carries no credential pin; PAT path unchanged |
| S3.1b POST-on-401 | Extend retry-once to POST **only** when the failure was 401 (publish/create calls). Non-401 POST failures are never retried (no double-send exposure) | Pins: POST 401→refresh→retry succeeds exactly once; 5xx/timeout POST never retried; recorded requests show no duplicate create. Depends on S3.1a; freeze rule applies |
| S3.2a env→`gh` deprecation warnings | Load-time warning when the `gh` rung resolves a token (surface = config load / token resolution; no doctor surface). Behaviour otherwise unchanged | Pins: `gh`-rung resolution warns; App-configured and env paths unaffected; existing App hard-fail pins stay green |
| S3.2b YAML `github_token` rung deletion | Delete the YAML rung (config field + resolution chain) **in Phase 3** (gate ruling superseding R27's "at cutover" and Phase 6 ownership). A config still carrying the rung fails load with an error pointing at App config / env migration; operator docs updated in the same PR | Pins: YAML rung rejected at load with the migration message; env-PAT (no App block) still loads; App paths unaffected. After S3.2a; breaking config change, called out in the PR |
| S3.3 Key-file mode refusal | Refuse a `private_key_path` file wider than 0600 at load (exactly-one key source already shipped). No reporting/doctor surface — the load refusal is the whole slice | Mode-matrix pins: 0600/0400 load; 0644/0660 refused; env-sourced key unaffected; PEM-never-logged pins stay green |
| S3.4a Adoption filter + supersession (**post-flip**) | Author-filtered sticky adoption (current identity only) **with** the create-new fallback in the same publish path: filter and fallback must land together (filter alone → publish errors or duplicate stickies every tick; fallback alone → PAT comments still adopted). PAT stickies orphan visibly; operator comments never edited/deleted. Bot-identity derivation per Bot hygiene, pinned here | Transport-level pins: PAT-authored marker never PATCHed under App identity; first bot sticky is a new comment; exactly one adoptable bot sticky per PR; **cold-cache run + per-identity cache discriminant clean** (no 304-masked auth breakage). Only after the §2.5 flip lands |
| S3.4b Rerun-trust exclusion (**post-flip**) | Bot-authored comments never count as operator rerun triggers | Pins: bot-authored trigger ignored; operator triggers unchanged. File-disjoint from S3.4a (parallel-safe with it); after the flip |
| S3.4c Duplicate bot-sticky convergence (conditional, **post-flip**) | Converge duplicate **bot-authored** stickies to one adoptable sticky — only if duplicates are observed in post-switch bake. Operator comments are never touched (S3.4a invariant carries into this slice) | Conditional slice: omit if bake shows no duplicates. If taken: convergence pin + operator comments byte-untouched pin. Depends on S3.4a |

### Acceptance gate

Phase 3 completes when: (1) this gate's rulings are recorded
(below); (2) S3.1a, S3.1b, S3.2a, S3.2b, S3.3, S3.4a and S3.4b
are landed with their acceptance pins green (S3.4c only if
triggered); (3) every identity-touching slice carries
**transport-level** pins — production-shaped construction
with recorded requests all authenticated; a doctor pass is
explicitly insufficient evidence; (4) S3.4a additionally
passes its cold-cache, per-identity-discriminant run;
(5) the §2.5 flip record's supersession sentence is
discharged by shipped S3.4a behaviour; (6) no
publishing-identity field exists in schema or captures.
Gate timing (formalise-now): S3.1a/S3.2a/S3.3 may complete
pre-flip and S3.1b/S3.2b per their dependencies, but the
gate closes only when the post-flip slices (S3.4a, S3.4b)
land — the phase is not "done" at the flip.

### Gate rulings (Jake, 2026-12-19 Europe/London)

Recorded at the Phase 3 gate; decision-log rows R07/R27–R31
amended in place to match. No open decision flags remain in
this section.

- Sequencing: formalise-now — S3.1a/S3.2a/S3.3 pre-flip
  (file-disjoint), S3.4a–S3.4c after the §2.5 flip, freeze
  rule as in Steps.
- Discovery: shipped semantics ratified (R31 — App-credentialed
  enumeration; per-owner resolution is the token-mint path);
  R07 amended to match (single App, per-owner resolution).
- PAT posture: YAML rung deletion lands **in Phase 3**
  (S3.2b), not Phase 6; `gh` rung deprecated by load-time
  warnings (S3.2a).
- Bot hygiene: definition above adopted; adoption filter +
  supersession land together (S3.4a), rerun trust separate
  (S3.4b), duplicate convergence conditional (S3.4c).
- JWT: shipped RS256/`jsonwebtoken` ratified; S5 spike
  struck (R30 amended). 401 matrix adopted (S3.1a/S3.1b,
  DELETE included as idempotent; R29 amended).
- Key custody: exactly-one source stands (R28 amended);
  wider-than-0600 key files refused at load (S3.3).
- Permissions: manifest above adopted (incl. Commit
  statuses read-only — shipped `ci_status` reads it on
  every head; Otto's flag, Jake 2026-12-19); Checks granted
  at install. No keygen command — R47 manual interim stands.
- Failure semantics: table above adopted (resolution =
  per-repo skip fail-closed; mint = warn-and-continue per
  repo, in budget; hop-0-only credential attach pinned).
- Evidence standard: transport-level pins mandatory;
  doctor surfaces out of Phase 3.
- Identity switch: cold-cache + per-identity discriminant
  gate inside S3.4a; publishing identity recorded nowhere
  in schema/captures.
- Factual verifications outstanding: none blocking (capture
  schema version deliberately unstated — no text in this
  section depends on it).

---

## Phase 4 — Check Runs + harness efficiency

Status: **Accepted** (Phase 4 gate — Jake rulings 2026-12-20
Europe/London; elaborated from the former outline). Both tracks
below are in-phase; M3 is closed declined-by-default. Implementation
runs as factory PR trains (Steps): drafting lanes run wide ahead of
the serialized gate lane, which merges one stacked head at a time.

Goal: publish review outcomes as GitHub Check Runs under the App
identity, and run the locked harness-efficiency programme —
measurement first, execution-only batching, scoped tools — without
prompt-text, verdict, or gate-band changes outside ablation arms.

### Non-goals (Phase 4)

- Inline PR comments and Check Runs annotations (R23, extended by
  ruling below: summary-only v1; annotations revive only on explicit
  rescind of that ruling).
- Webhooks (R49 stands unamended; X1 is a held-note with Phase 6
  revisit — spike evidence held draft, no wiring slice in-phase).
- Prompt-text, verdict, or gate-band changes outside ablation arms;
  verifier/synth parallelism; deadline-policy changes (except the
  bounded warm wait if H2 opens).
- Exec sandbox / two-phase dispatch (Phase 5): H5 lands seam fields
  only.
- Any `CaptureRecord` schema change beyond the two additive
  provenance fields in H5.

### Frozen facts (verified at the merged head at this gate)

- App identity landed (Phase 3); the Checks permission was granted
  at install — no new permission request gates Track A.
- Sticky cost footer shipped (#723, R51) behind
  `auto_review.show_spend`; no Check Run path renders cost yet.
  A3 is that half.
- Tool execution is serial per reply (`loop.rs` awaits each
  `execute_tool` in call order); lanes fan out via `join_all`
  (`mod.rs`) under one shared absolute deadline. Usage is persisted
  per response (`cache_read` per response in captures), so the H0
  cache baseline needs no new plumbing.
- Lab discipline exists: `lab_soak_test.rs` arms
  (`Arm::Control/OrderOnly/OrderNudge`), B4 aggregator criteria,
  paired-replay Tier-G statistics (`tests/replay/stats.rs`).
- Prime ordering and the 256 KiB trim shipped (#841/#839): trim
  stubs concentrate fetch demand where C2 pays (H1b premise holds).
- The §2.5 flip landed: captures now span two engine regimes
  (`oci` containment vs in-process). H0 baselines are therefore
  regime-segmented (below); pooled cross-regime numbers are not
  quoted.
- R08 live backend is undecided (X0): recorded before A2 design
  finalises (Phase 0 open question).

### Decision-log amendments (apply in the spec PR)

- R23 extended: annotations deferred with inline comments
  (summary-only v1, ruling 2026-12-20).
- R26: the lifecycle table below is normative from this elaboration.
- R49 stands unamended for webhooks (X1 held-note).
- Rulings recorded: both tracks in-phase; M3 closed
  declined-by-default (revisit only per H4).

### Steps — PR trains

Trains are stacked PRs with named rebase points. Track A and Track H
touch disjoint surfaces (publishing vs engine loop) and alternate in
the gate queue without textual conflict; within a train, each PR
rebases onto its parent's merged head at its gate slot. Tomorrow's
prerequisites (#748 multi-entry blob cache, the diet stack, S4
verifier/synth send deadlines) take the first gate slots ahead of
H1; H0 drafting overlaps them and rebases. Candidate slices
PR-H0b, PR-HV and PR-HP join the train at their stated points, each
opening only on its Slice 0 verdict (H0b rides near H0/PR-H1; HV
slots before or alongside PR-H1; HP stacks on PR-H1b).

#### Train A — Check Runs publishing

| Step | What | Where | Size | Acceptance |
|---|---|---|---|---|
| PR-A1 (A1+A2) | Checks client (create in-progress → update completed, App-installation scoped, bounded retry) + finalize wiring publishing/updating the check run; additive `check_run_id` state field (`#[serde(default)]`, nullable; `review_id` reserved unused, R09); R26 lifecycle table below implemented as written. One PR deliberately: the client alone is dead code, and its pins only bite against the lifecycle | `src/github/` (checks client); finalize path; state schema additive field; `tests/github/` + finalize pins | M | Wiremock pins create/update/conclusion-mapping; finalize-twice updates (never duplicate-creates); crash between create and finalize recovers next tick (completes or supersedes, never orphans silently); pre-field state files decode (`None`); sticky behaviour unchanged |
| PR-A2 (A3) | Cost footer in the check-run summary (R51 second half): tokens + tool calls + wall time + models behind the existing `show_spend` posture | check-run render path; shared footer text with sticky where identical | S | Rendered-output pins label source consistently with the sticky footer; maximal-fixture render fits the Checks output cap alongside the collapsed section (cap pin — the interaction is designed-for, not discovered live) |

Annotations are **not** a step: A4 is a deferred record under the
R23 extension (summary-only v1). It revives only on explicit
rescind of that ruling, as a new conditional slice after PR-A2.

#### Train H — harness efficiency (locked plan, as amended)

| Step | What | Where | Size | Acceptance |
|---|---|---|---|---|
| H0 (Slice 0 + 0b) | Measurement, no production change: per-route (provider × route × model) first-send `cache_read` matrix split by lane ordinal (core-pack-prefix nuance stated); tool-wall share; retry/429 counts; peak tool concurrency; tool-calls-per-reply distribution (per-lane mean/max batch size — decides whether M4's win is execution parallelism or model emission rate; prod-estimable from loop_stats executed_calls/rounds_run, lab rows direct); verifier serial wall. Hit ratios computed over the measurable subset (responses carrying `cache_read`), with per-cell coverage reported; cells under 50% coverage read unmeasurable, never zero. Lab-only per-call duration taps (0b). Re-verifies the #748 blob-cache shape on current main (plan text asserted it landed; at `787762e` it was single-entry) | `tests/unit/` aggregator over exported captures/lab rows; lab taps test-side only; no `src/` behaviour change | S | Report published with every baseline stamped (engine regime × route × model id × prompt hash × diet regime — regime-segmentation rule: pooling across any axis value is banned; prompt hash = sha256 over the concatenated first-send system+user contents, template identity only and blind to runtime diet behaviour, so diet regime is stamped separately — lab rows carry `diet_regime` read from the running binary (`evict_rewrite` pre-#745, `append_only` post-#745), production captures segment by capture timestamp against the recorded #745 merge boundary (boundary date + SHA recorded in the H0 report); a cohort that cannot be regime-assigned is labelled unsegmented, never pooled); numbers gate H1/H2/H4 verdicts |
| PR-H0b (prep fetch) | Parallel prep diff fetch: prep's per-file diff waits are sequential today (`prep.rs` awaits each fetch in index order); fetch concurrently within existing bounds while cap decisions (skip/oversize/secret classification) stay serial by index — identical manifests, identical prime, only wall removed (est. 1–3s at 100 changed files). Small, low-risk; rides near H0/PR-H1 | `src/review/engine/prep.rs`; tests | S | Manifest/prime equality pins vs serial baseline (byte-identical prep output); wall pin at representative file counts. Builds unless H0 shows prep fetches are a negligible wall share (build cost is small; the bar is correspondingly low) |
| PR-HV (verifier clusters) | Parallel verifier clusters: cluster verification is a serial loop today (`verifier.rs`); verify independent clusters concurrently with cap accounting moved to a reservation model (budget reserved per cluster at launch, settled at completion — caps never overshoot by fan-out width); per-call blinding preserved (each verifier call still sees exactly one cluster, no sibling leakage); deterministic gate unchanged (pure function of verified results, order restored before gating) | `src/review/engine/verifier.rs`; verifier/loop tests | M | Gated on H0's verifier-tail share (prior estimate 20–60% of post-lane tail on finding-heavy runs — measured, not assumed): builds only if the tail share is material. Pins: reservation-cap overshoot impossible under staggered completions; blinding (no cross-cluster content in any call); gated output byte-identical to serial verification given the same per-cluster results. Dependency: stacks on the H0 verdict; slots before or alongside PR-H1 at gate judgement (disjoint surface — verifier cluster loop vs tool execution block) |
| PR-H1 (Slice 1 + Slice 3 bootstrap) | M4 execution-only batching: one reply's independent tool calls execute concurrently (global subprocess semaphore ≤ 8 across lanes, in-batch single-flight dedupe), results appended strictly in call order (message sequence byte-identical given same results); per-tool delay seam (the model-latency delay fake does not instrument tool execution); kill-switch default-off; Slice 3 arm + reporting bootstrap (batching flag via `LoopBudgets`, order-digest determinism gate). If H0 shows median batch size 1, execution-only parallelism is at its ceiling and any emission nudge (≤3 calls/turn prior) goes through a Slice 3 ablation arm, never direct-to-production | `src/review/engine/loop.rs` (execution block only); `tests/review/engine_loop_test.rs`; `tests/eval/lab_soak_test.rs` arm | M | Batch wall < sum of per-tool delays; per-call error isolation; order preserved under staggered completion; `paths_read` equality vs serial baseline. Default-on only on H0 tool-wall evidence + dogfood readout. Default-on only if H0 median tool-wall share ≥10% (B3 gate); below 10% the kill-switch default-off stands |
| PR-H1b (C1–C3) | Scoped tools, custom in-process only (no stock binaries — verdict on architecture: checkout/exec/licensing): C1 multi-pattern search bundle (one shared cumulative byte cap PLUS per-pattern sub-caps and withheld breakdowns — aggregated secret counts are an existence oracle), C2 hunk-anchored fetch on existing validated read paths, C3 test-pairing lookup; at most one new model-visible tool name | `src/review/engine/tools.rs`; tests | M | Secret-heavy fixture pin; C1 measured against sequential search in a live paired arm (~3-pattern prior — emission accuracy degrades with fan-out); replay A/B on #246-shape cases under Slice 3 discipline. Ships after prime ordering (landed) and behind PR-H1 |
| PR-HP (speculative prefetch) | Speculative read prefetch, shadow-first: a predictor proposes likely future reads (targets: test-pairing candidates from C3, files named in the current read) and prefetches off the critical path; discarded predictions never enter history, prompts, or gates by construction (zero history/gate impact — predictions are discarded, not consumed). Mechanism class: speculative prefetching is measured practice in published harness studies; imported numbers motivate only — local capture data is load-bearing. The shadow experiment over existing captures (hit-rate × hidden-ms) runs before any runtime exists | predictor + prefetch seam (default-off; demand reads unchanged); shadow harness over captures in `tests/` first | M | Build slice opens ONLY if both gates pass on H0/shadow evidence: tool-wall ≥15% of round wall AND shadow hit economics positive (hit-rate × hidden-ms exceeds predictor + wasted-fetch cost); ships default-off behind kill-switch. Stacks on PR-H1b (C3 targets). Pins: discarded predictions absent from messages, history, and gate inputs; prefetch traverses the same validated read paths as demand reads (no widened surface) |
| PR-H5 (Slice 5) | LabResult seam fields (lab envelope only: `exec_outcome`, `exec_exit_code`, `exec_duration_ms`, stdout/stderr sha256 over scrubbed text + byte length, `image_digest`, named `phase_timings_ms` fields — no free-form map; additive+defaulted = no bump, rename/retype = bump) + capture provenance (B4: additive `worker_binary_sha256` + `image_digest` on `CaptureRecord`, stamped at the persist seam) + User-Agent enumeration pin (`caduceus/<version>` already ships on LLM/pricing/GitHub clients; pin over client construction sites) — the sole sanctioned CaptureRecord addition in Phase 4; all other seam fields stay on the lab envelope | lab envelope (soak rows); capture persist seam; client construction sites; tests | S | Old rows decode (serde-default pins); dogfood capture proves stamped pin == digest (daemon/image skew currently silent — only `engine_version` recorded); digests only, never raw output |
| H2 (Slice 2) | Decision gate, redesign-or-decline: the original spawn-sequencing premise is false by geometry (B1) — lane focus sits second in the system message, before schema and prime, so sequencing warms only the ~4.2KB core pack, never the 65–235k-token prime. Shapes that remain: (i) prompt-restructure arm (lane focus after schema, or explicit `cache_control` markers — none exist in `src/llm/` today) behind ablation, live stratified gate only (fakes cannot measure provider prefix cache), wait bounded by min(derived bound, remaining/4) charged to lane 1, lane-skip/partial-verdict abort readout; or (ii) recorded decline-by-geometry on H0 numbers. Warm-wait bound derives from H0 data, never a guessed constant | arm: `finder.rs` prompt assembly + `mod.rs` fan-out; decline: spec record only | — | Decision recorded with H0 split first-send numbers attached; no build without the arm verdict |
| H4 (Slice 4 / M3) | **Closed declined-by-default.** The term has no agreed definition (candidates ranked in the locked plan; budget-discount reading rejected as double-counting). No PR, no criteria, no gate slot. Reopens only if 0b lab taps ever measure a shape worth defining AND the term is pinned; the decline then carries the H0 numbers as its record | spec record only | — | Decline stands unless both reopening conditions are met and recorded |

Slice 3 discipline applies to every H claim (PR-H1 carries its
bootstrap; later slices extend the aggregator, not the format):
mechanics claims from lab fakes, behaviour claims from live paired
replay only; ≥3 repeats per case, median + pooled with spread,
counted-vs-billed split, retry/429 in every denominator, Tier-G
decision before any "win" is claimed; control re-runs on model
change (model drift expires baselines).

#### Track X — records, not builds

- **X0 R08 backend decision (blocks PR-A1 design finalisation
  only).** Record the live backend (`caduceus status`): if SQLite,
  the one-time JSON import precedes A2's state-field landing on the
  new backend; if JSON stays, PR-A1 lands additive fields directly.
  A1/H0 are unaffected and may draft ahead of the ruling.
- **X1 Webhook held-note.** Webhooks stay out of 3.0.0 under R49
  (ruling 2026-12-20). The log-only receiver spike (#836) is held
  draft as feasibility evidence; revisit at Phase 6 scoping with
  poll-only (120s) as the standing mechanism until then. No Phase 4
  wiring slice exists for X1.

### Check lifecycle (R26)

States: `queued` → `running` → `completed` (conclusion:
`success` | `failure` | `cancelled` | `timed_out`), plus
`superseded` (terminal, from any non-completed state).

| State \ Event | finalize begins | publish succeeds | publish fails | new review claims the PR | daemon restart |
|---|---|---|---|---|---|
| `queued` | → `running` (create in-progress) | — | stay `queued`, retry next tick | → `superseded` (update output to name supersession) | → `queued` (republish attempt) |
| `running` | — | → `completed` (conclusion from verdict) | stay `running`, retry next tick | → `superseded` | → `running` (resume publish; never duplicate-create — `check_run_id` is the handle) |
| `completed` | — | — | — | stays `completed` (historical; new run gets a new check) | — |
| `superseded` | — | — | — | — | — |

Invariants: at most one non-completed check per PR at a time;
`check_run_id` absent (pre-A1 state files) decodes to `queued`-equivalent
on first finalize; publish failure never fails the review itself —
the sticky path remains the fallback surface.

### Acceptance (phase)

Phase 4 closes when: check runs publish on the dogfood route with
lifecycle captures proving the R26 table (PR-A1) and the cost footer
renders within cap (PR-A2); the H0 report is published with H1/H2/H4
verdicts recorded (build, arm, redesign, or decline — each on its
measurement); H5 provenance fields are proven on dogfood captures
(pin == digest); candidate slices PR-H0b/PR-HV/PR-HP each carry a
recorded Slice 0 verdict (build or decline on their gates, per Step
table); X0 is recorded; and the Q1/Q2 rulings (webhook
stay-out, summary-only annotations) stand in the decision log. No
claim in the phase record exceeds its lab/Tier-G evidence.

### Open questions → later gates

- Annotations: revives only on explicit rescind of the summary-only
  ruling (R23 extension); minimal-set ergonomics measured then.
- Webhooks: Phase 6 home decision; spike #836 held as evidence.
- M3: reopens only on Slice 0b measurement + pinned term definition.
- Phase 5 fills the H5 LabResult seam (`exec_*` fields) — no schema
  surgery owed there if this phase lands as specified.
- R08 migration (if X0 lands SQLite): one-time JSON import precedes
  PR-A1's field landing; sequencing recorded at X0.

---

## Phase 5 — OCI verification lab (outline)

PHP lab image · daemon lab profiles · two-phase dispatch · LabResult ·
private-client PHP golden path · effort/repro. Lab commands from daemon config only.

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
