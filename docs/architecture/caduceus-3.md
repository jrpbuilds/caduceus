# Caduceus 3.0 — living architecture

Status: **Draft** (Phase 0–3 sections Accepted — Phase 3 closed
2026-12-21 (Jake); Jake rulings 2026-12-19 Europe/London;
Phase 4 Accepted (Jake rulings 2026-12-20 Europe/London);
Phase 5 elaborated (Jake rulings 2026-12-21 Europe/London);
Phases 6–7 are outlines until their gates). Trunk-based:
phases 0–5 merge to `main`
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
| R08 | State backend | Accepted direction (Phase 4) | Prefer SQLite-only writes + one-time JSON import; X0 records the live backend before PR-A1 merges; drafting may precede the record |
| R09 | Additive state fields | Accepted (Phase 4) | `check_state`, `check_head_sha`, nullable `check_run_id` + lane state/error fields via `#[serde(default)]`; `review_id` reserved unused until its first consumer |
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
| R23 | Inline PR comments | Accepted | Deferred past 3.0.0; Check Runs annotations deferred with inline comments; summary-only v1 (Phase 4 ruling 2026-12-20) |
| R24 | Presentation | Accepted | Sticky table + Check Run canonical — **amended 2026-12-19**: `publication_mode: update_notify_on_change` hybrid shipped (`e4f3f44`): the sticky comment updates in place and one fresh notify comment is posted only on verdict change (first publication included), exactly once after the sticky publish succeeds. Modes: `update` (default), `new_comment`, `update_notify_on_change` |
| R25 | Check conclusions | Accepted | `failure` iff Fail, `success` iff Pass, `neutral` skipped/superseded; never `REQUEST_CHANGES`; **ruled exception 2026-12-21** (Jake): Pass-with-warnings → `neutral` (Partial-no-Fail inherits the Warn value) — `failure` iff Fail remains absolute (partial never overrides Fail) |
| R26 | Check lifecycle | Accepted (Phase 4 ruling 2026-12-20) | Lifecycle table in Phase 4 section is normative |
| R27 | PAT posture | Accepted | Delete YAML `github_token` rung **in Phase 3** (step S3.2b; Jake, 2026-12-19 Europe/London — supersedes "at cutover" and Phase 6 ownership); env→`gh` deprecated with load-time warnings (S3.2a); App-configured ⇒ App-exclusive hard-fail |
| R28 | App key naming | Accepted | Exactly one of PEM env var or key path (both/neither = load error; Jake, 2026-12-19 — supersedes "env wins" precedence); key path refused at load when wider than 0600 (S3.3); never inline; PEM never retained or logged |
| R29 | 401 refresh | Accepted | Refresh-retry-once (Jake, 2026-12-19): GET/PATCH/DELETE (DELETE idempotent) retry once after token refresh (S3.1a); POST only on 401 (S3.1b); mint-endpoint failures take the failure-semantics mint row, not R29 retry; no conditional-GET replay against pre-refresh cache entries |
| R30 | JWT crate | Accepted | `jsonwebtoken` 12 + `rust_crypto` ratified as shipped (Jake, 2026-12-19); RS256 only (iat backdate 60s, exp 540s); **S5 spike struck** — no spike gate remains |
| R31 | Empty `watched_repos` | Accepted | Empty = all repositories enumerated via the App-credentialed installations listing (JWT-authenticated `/app/installations` pagination, budget-guarded — enumeration, distinct from per-owner resolution on the token-mint path); non-empty configured list wins — **ratified as shipped (Jake, 2026-12-19)** |
| R32 | Lab commands | Accepted | Daemon config only v1; never PR-head |
| R33 | Fork lab | Accepted (Phase 5 ruling 2026-12-21) | Separate deny-by-default `lab_fork_policy`; `allow_fork_prs` does not enable lab |
| R34 | Lab network | Accepted | Two-phase only (drop single-phase shortcut) |
| R35 | Lab cache | Accepted | No cache mount v1; no shared cache |
| R36 | Lab effort | Accepted (Phase 5 ruling 2026-12-21) | Per-profile daemon-config default; allowlisted rerun may raise to `high`; allowlist in daemon config, raise echoed in results |
| R37 | Repro | Accepted | Deterministic v1 (trusted profile test at base vs head) |
| R38 | Lab image | Accepted (Phase 5 ruling 2026-12-21) | `caduceus-lab`, amd64-only v1, digest-pinned, pull-policy reuse; multi-arch deferred |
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
> - Build state flipped: flip commit `489a657` (PR #838, engine
>   default flip) on the cutover head incl. the #774 fix
> - Band/lane sign-off state: unsigned — risk accepted as recorded
>   flip contents under R52 (no §1.9 signature claimed)
> - Rollback trigger: owed-by-runbook — observable signal per the
>   #564 G-list, recorded in the Phase 4 deploy/runbook hooks
>   before any Phase 4 deploy (placeholder until then)
> - Sticky supersession (Phase 3 identity switch): bot posts new
>   stickies; operator PAT stickies orphan visibly; daemon never
>   deletes operator comments.
> - Pre-flip snapshot (prudence, non-gating): owed-by-runbook —
>   taken/skipped + path recorded in the Phase 4 deploy/runbook
>   hooks at deploy time (placeholder until then)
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

Status: **Accepted — closed 2026-12-21 (Jake)** (Phase 3 gate —
Jake rulings 2026-12-19 Europe/London; elaborated from the former
outline per L165; closure record at the end of this section).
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

**21 Dec 2026 (Jake): Phase 3 closes now.** All gate slices
landed: S3.1a (#696, `740bb1d`), S3.1b (#706, `a931a84`), S3.2a
(#697, `17a530e`), S3.2b (#701, `236f603`) and S3.3 (#698,
`2775756`) on 2026-12-19; the §2.5 flip (`489a657`) on
2026-12-20; post-flip S3.4b (#707, merged #842) and S3.4a (#699,
merged #843) on 2026-12-20 Europe/London. Acceptance items
(1)–(6) above are satisfied — transport-level pins green
(incl. S3.4a's cold-cache / per-identity discriminant run), the
flip record's supersession sentence discharged by shipped
S3.4a, no publishing-identity field in schema or captures.
Epic #667 closed.

**S3.4c disposition: not triggered — slice omitted.**
Post-switch bake through 2026-12-21 shows no duplicate
bot-authored stickies: sampled post-switch PRs (#887, #888,
#891) each carry exactly one adoptable `caduceus-review[bot]`
sticky, and no duplicate observation is recorded on #708.
#708 stays open (phase-4, Backlog) as the standing contingent:
if duplicates are ever observed, convergence lands under that
ticket with its pins intact. The live-permission record above
is unchanged — `issues:write` removal remains the owner's
action in App settings.

---

## Phase 4 — Check Runs + harness efficiency

Status: **Accepted** (Jake rulings 2026-12-20 Europe/London;
elaborated from the former outline). Both tracks below are
in-phase; M3 is closed declined-by-default. Implementation runs
as factory PR trains (Steps): drafting lanes run wide ahead of
the serialized gate lane, which merges one stacked head at a
time. No build PR opens before the §2 spec amendments in this
section land and the probes listed under Train A/H report.

Goal: publish review outcomes as GitHub Check Runs under the App
identity, and run the locked harness-efficiency programme —
measurement first, execution-only batching, scoped tools —
without prompt-text, verdict, or gate-band changes outside
ablation arms.

Terms used in this section (first-use definitions): **finalize**
is the publishing phase of a review run (sticky/check publication
after the verdict exists). **Dogfood route** is the
`caduceus-review` App installation reviewing `jrpbuilds/caduceus`
itself. **Gate lane/slot** is the single serialized merge lane;
a slice's **gate slot** is its turn there, and **gate judgement**
is the decision taken at that slot. **B1** is the lane-focus
geometry fact (focus sits second in the system message). **B3**
is the batching gate (H1 default-on needs expected-saving
evidence, Train H H0 rows/PR-H1). **B4** is provenance skew detection
(daemon/image/binary digest mismatch, PR-H5/H5a). **S4** is the
finder-path wall-clock deadline racing landed under #829
(#835 carries the verifier/synth remainder; PR-HV depends on
#835). **Diet stack** is #745 (append-only ingest shaping) plus
the #746 plateau-candidate lineage. **Seed shapes** are the
seeded-defect corpus shapes used by the L2 soak/lab programme
(SYN-L2 composite cases). `review_id` stays reserved-unused
and lands with its first consumer (recorded choice, R09).

### Non-goals (Phase 4)

- Inline PR comments and Check Runs annotations (R23, extended
  by ruling below: summary-only v1; annotations revive only on
  explicit rescind of that ruling).
- Webhooks (R49 stands unamended for webhooks; X1 is a
  held-note with Phase 6 revisit — spike evidence held draft,
  no wiring slice in-phase). R49 scope sentence (Jake ruling
  2026-12-21): R49 "shared cache" bars cross-installation/shared
  services; daemon-local per-repo memoization pinned to
  (merge_base, head_sha) is inside the line.
- Prompt-text, verdict, or gate-band changes outside ablation
  arms; verifier/synth parallelism **except the gated PR-HV
  slice** (Jake ruling 2026-12-21: PR-HV kept as a gated slice —
  numeric gate, provenance, and deadline semantics in its row;
  hard dependency on #835 landing); deadline-policy changes
  (except the bounded warm wait if H2 opens).
- Exec sandbox / two-phase dispatch (Phase 5): H5 lands seam
  fields only.
- Any `CaptureRecord` schema change beyond the sanctioned
  list: the H5 provenance fields (PR-H5a minimal `worker_binary_sha256` + `image_digest`; full H5a v16 adds `image_repo_digest`, `image_pin_digest`, `execution_regime`) **plus** this
  amendment's visibility-only timing/retry echoes — per-lane
  tool-exec ms and model-send ms aggregates on
  `CaptureLaneLoopStats` (serde-default, skip-at-default per
  the T5 precedent); per-run `prep_ms`, `verifier_ms`,
  `synth_ms`; per-response HTTP attempt count and retry-sleep ms on
  `TokenUsage` (retry-sleep derived from the client's existing
  slept accumulator — no new accounting); route echo going
  forward as the closed-set `route_class` only
  ({`local`,`private`,`public`,empty} — raw host/origin never
  persisted). The H5 sanction list grows
  by this amendment. No behaviour, prompt, or gate change —
  visibility only. `phase_timings_ms` (lab envelope) is never
  B3 evidence.

### Frozen facts (verified at the merged head at this gate)

- App identity landed (Phase 3). The Checks permission is
  *reported* granted at install; live per-installation
  verification is probe P1 (below) — Track A builds do not
  assume it on either installation.
- Sticky cost footer shipped (#723, R51) behind
  `auto_review.show_spend`; no Check Run path renders cost
  yet. PR-A2 is that half.
- Tool execution is serial per reply (`loop.rs` awaits each
  `execute_tool` in call order); lanes fan out via `join_all`
  (`mod.rs`) under one shared absolute deadline. Per-response
  `cache_read` is persisted today; per-call durations and
  retry/attempt counts are **not**, which is why H0-ECHO
  (below) precedes any production-cell verdict.
- Lab discipline exists: `lab_soak_test.rs` arms
  (`Arm::Control/OrderOnly/OrderNudge`), B4 aggregator
  criteria, paired-replay Tier-G statistics
  (`tests/replay/stats.rs`).
- Prime ordering and the 256 KiB trim shipped (#841/#839):
  trim stubs concentrate fetch demand where C2 pays (H1b
  premise holds).
- The §2.5 flip landed (flip commit `489a657`, PR #838):
  captures span two engine regimes (`oci` containment vs
  in-process). H0 baselines are therefore
  regime-segmented (below); pooled cross-regime numbers are
  not quoted. Every H0 report stamps the gate SHA its
  baselines were measured at; baselines straddling a
  prerequisite merge expire per the Steps expiry rule.
- Prerequisites, defined by issue/PR link: **#748** is the
  shared-instance blob-cache issue; **#770** is the open
  multi-entry blob-cache draft implementing its
  byte-identical sub-case. **S4** is finder deadline racing
  (`complete_with_deadline`, #829 lineage; #835 remainder).
  **Diet stack** = #745 append-only shaping (draft PR #772,
  2a sub-case) + #746 plateau candidate (draft PR #766).
- X0 rule (single normative statement, repeated at X0 and in
  Open questions): X0 blocks PR-A1 merge, not drafting; if
  SQLite-primary, import slice PR-A0-IMPORT lands before
  PR-A1's state field; if JSON-primary, PR-A1 lands directly.
  Operator probe (2026-12-21): live state today is hybrid —
  JSON-primary operative queue/state, SQLite partial
  (`oci_runs`/`leases` live) — so the import, when it fires,
  migrates the JSON-primary stores. Branch today is
  JSON-primary: PR-A1a lands directly and PR-A0-IMPORT does
  not fire unless the formal P8 record lands SQLite-primary;
  the formal X0 record is still owed at probe-P8 close.

### Decision-log amendments (applied by this elaboration)

- R23 extended: Check Runs annotations deferred with inline
  comments; summary-only v1 (Phase 4 ruling 2026-12-20).
- R26 Accepted: the lifecycle table below is normative.
- R49 stands unamended for webhooks (X1 held-note), with the
  shared-cache scope sentence in Non-goals (Jake ruling
  2026-12-21).
- R08 Accepted direction: SQLite-preferred; X0 records the
  live backend before PR-A1 merges (drafting may precede).
- R09 Accepted: additive `check_state`, `check_head_sha`,
  nullable `check_run_id`, and lane state/error fields via
  `#[serde(default)]` keyed per installation+PR; `review_id`
  reserved-unused until its first consumer.
- Rulings recorded: both tracks in-phase; M3 closed
  declined-by-default (revisit only per H4); PR-HV kept as a
  gated slice (2026-12-21); Track A on by default behind a
  real operator flag (2026-12-21, §Check lifecycle).

### Steps — PR trains

Trains are stacked PRs with named rebase points. Track A and
Track H are *mostly* disjoint (publishing vs engine loop);
named couplings are corrected-for, not assumed away: the
finalize/persist seam is shared by PR-A1c wiring and PR-H5a
stamping in the same tick flow; `Cargo.toml` test
registration is a shared conflict point; PR-A2 footer
counting semantics are touched by H1/HV/HP rows; PR-H5b's
User-Agent enumeration includes PR-A1b's new client site.
**Gate order (serialized):** spec → probes/record →
PR-A0-IMPORT (if SQLite-primary) → PR-A1a state → PR-A1b
client →
PR-A1c wiring → H0-ECHO → H0-AGG → PR-A2 footer → conditionals
(PR-HPREP, PR-HV, PR-H1 core+arm) → PR-H1b-C2C3 → PR-H1b-C1 →
PR-HP-SHADOW → PR-HP (if gated in) → PR-H5a/H5b → PR-H1-ON
(if gated in) → H2 (+arm if redesign) → runbook rehearsal →
close records. H0-ECHO/H0-AGG ride PR #912 ahead of Train A
(2026-12-21), ahead of this chain; the chain governs the
remaining steps. "Alongside" means parallel drafting, serialized
merge. WIP discipline: ≤2 open PRs, stack depth ≤2, undraft
only at gate slot, one rescan per rebase budgeted; conditional
slices open no PR until their verdict is recorded.

Prerequisite rationale differs per gate (no blanket hard
order): #748/#770 blob-cache shape → tool-wall validity for
H0/H1 (a multi-entry cache changes measured fetch demand);
#745/#746 diet stack → cache denominators (and the plateau
sub-axis); S4 → PR-HV only (deadline semantics), not H1.
H1's execution-only core is prompt-identical, so it is
**decoupled** from #745/#746 adoption gates (Jake ruling
2026-12-21; the expiry rule below covers the denominators —
hard-ordering rejected: it parks a prompt-identical slice
behind spend-gated paired replay for no correctness gain). Tomorrow's prerequisites take
the first gate slots ahead of H1 where their rationale
applies; H0 drafting overlaps them and rebases. **Expiry
rule:** baselines measured before a prerequisite lands expire
for the affected estimators; a scoped delta re-measure on the
new regime precedes any default-on. Decoupled fallback when
the shipping-regime cell is under min-N: live lab arm on the
target regime plus dogfood soak. No silent pooling, no silent
stall. Candidate slices PR-HPREP, PR-HV and PR-HP join the
train at their stated points, each opening only on its gates.

#### Train A — Check Runs publishing

| Step | What | Where | Size | Acceptance |
|---|---|---|---|---|
| PR-A0-IMPORT (conditional, X0=SQLite-primary only; today's hybrid JSON-primary stores are what it migrates) | One-time JSON→SQLite state import, single cutover, idempotent; lands before PR-A1's state fields exist on SQLite (X0 rule above). Scoped out of Phase 4 by R08-row decision if X0 lands JSON. | state store migration path; tests | M | Fidelity pins (row-for-row decode equality on fixtures); re-run is a no-op; rollback paragraph in slice (revert = restore pre-import store snapshot); downgrade cliff named: mixed-version store refusal is explicit, never silent |
| PR-A1a (state machine) | Pure check-lifecycle FSM + additive persisted fields `check_state`, `check_head_sha`, `check_run_id`, lane state/error fields (serde-default, dual-backend: JSON fields; SQLite columns + schema bump with old-row decode). No client, no wiring. | state schema; `src/review/` state machine; tests | M | Every §Check-lifecycle table cell pinned as FSM transitions; pre-field rows decode to queued-equivalent; keying per installation+PR pinned; `review_id` untouched (first-consumer rule) |
| PR-A1b (client) | Checks client verified against probes: create in-progress, complete with output, PATCH completed, list-adopt recovery, supersede-complete. No finalize wiring. | `src/github/` checks client; wiremock pins | M | Probe-reported status codes/bodies honoured (no assumed semantics); POST retry only behind adoption-proves-absence (P7 listing); per-field byte-cap + title-length pins incl. maximal multibyte fixture; complete-twice behaviour pinned as probed; `name=caduceus-review`, `head_sha=<review head SHA>` binding pinned |
| PR-A1c (wiring) | Finalize wiring publishing/updating the check run per the normative table: sticky-first ordering (lane errors never propagate into sticky backoff), create at finalize-begin (decision below), error taxonomy + applies fork/static-auth gates and self-exclusion. | finalize path; ci_status reader (app/name fields); tests | M | Wiremock/tick pins for every lifecycle cell; crash between create and persist recovers via list-adopt next tick; finalize-twice updates, never duplicate-creates; fork PRs sticky-only and static-auth disabled per gates (J-8 provisional gates below); dogfood enablement gated on P1/P2 readout; own-app/own-name runs excluded from admission rollup while another app's failure still rejects (standalone pin); rerun-after-Fail admitted, not CI-rejected; sticky behaviour byte-unchanged |
| PR-A2 (footer) | Cost footer in the check-run summary (R51 second half): tokens + tool calls + wall time + models behind the existing `show_spend` posture; shared footer extractor with sticky; footer reserve shipped in PR-A1c's render from day one (reserve = rendered footer length when `show_spend` on; 0 when off and no meta). | check-run render path; shared footer extractor | S | Rendered-output pins label source consistently with the sticky footer; per-field ≤65,535 UTF-8 bytes (summary and `text` each) on a maximal multibyte fixture; over-cap priority pinned (verdict/footer preserved, findings truncated first with marker); no `annotations` field sent (shape pin); sticky rendering byte-identical |

Annotations are **not** a step: A4 is a deferred record under
the R23 extension (summary-only v1). It revives only on
explicit rescind of that ruling, as a new conditional slice
after PR-A2.

Probes gating Train A builds (read/observation-only, §3 of
the synthesis plan): P1 live App permissions per installation;
P2 trial-repo lifecycle spike (create/complete/re-PATCH/
complete-without-output/rerequest codes and bodies); P3
fork-head create 201-vs-422; P4 ruleset trial (required name,
`neutral` pass / `failure` block, latest-per-name); P5 byte
boundary 65,535/65,536 multibyte and title length; P6 dogfood
self-review rollup behaviour; P7 adoption listing semantics;
P8 live backend record (`caduceus status`). Probe outcomes
feed the J-8 provisional postures below; client/wiring builds
wait on P1–P5/P7, self-exclusion wording on P6.

#### Train H — harness efficiency (locked plan, as amended)

| Step | What | Where | Size | Acceptance |
|---|---|---|---|---|
| H0-ECHO (instrumentation) | Visibility-only production echoes sanctioned in Non-goals: per-lane tool-exec ms + model-send ms aggregates, per-run `prep_ms`/`verifier_ms`/`synth_ms`, per-response HTTP attempt count, route/config echo as closed-set `route_class`, plus the Addendum-A exact-path aggregates `batch_saving_ms` (Option) and `tool_rounds` on `CaptureLaneLoopStats` (per-round values stay lab-only in H0-TAP, never on the production record). Test-side forwarders only where a field is lab-consumed. No behaviour change. Presence baseline: every launched Ok lane stamps `Some(_)` on the tool-exec/model-send/batch-saving aggregates — `Some(0)` is an echoed measured zero (single-shot lanes stamp `Some(0)` aggregates with `tool_rounds = 0`), `None` is not-echoed/pre-bump and never reads as 0; all four lane aggregates share this one presence rule. | capture/record types; persist + response seams; decode pins | M | Old rows decode (serde-default pins, capture side); dogfood capture populates every echoed field; per-lane aggregates reconcile under the concurrency-corrected bound — each part ≤ run window, serial sum ≤ run window single-lane only (sum-of-parts pin; prep precedes the window and stays out; run-window timestamps are epoch millis); aggregates only — no prompt contents, no per-call rows on the production record |
| H0-AGG (measurement + report) | Aggregator over exported captures/lab rows. Estimators pinned here: tool-wall = Σ per-call tool durations ÷ Σ round wall over dogfood captures in the stated retention-bounded window, median per run, bucket-stratified by reviewable_files/total_churn, bootstrap CI over runs; expected batch saving = E[Σ−max] ÷ round wall from joint batch×duration samples (H0-TAP + echoes). Batch distribution: mean from production totals (`executed_calls/rounds_run`); median/max from per-response `tool_calls` on tool-bearing replies (final/repair rounds separate; blind-`None` coverage stated); lab-row distribution labelled mechanics only. Cache matrix: ratio = `cache_read` ÷ `prompt_tokens` over the measurable subset (responses carrying `cache_read`), coverage = measurable ÷ all sends incl. blind rows, cells under 50% coverage read unmeasurable; route = endpoint class (no double-count vs model id); lane ordinal = definition order (stated; first-send ceiling ≈ core-pack/prime, reported with absolute first-send `cache_read` tokens + core-pack reference); first-send = first response overall per lane-run, blind-first its own cell state. Verifier tail output stratified by cluster-count bucket; `prep_ms` split listing-vs-fetch; attempts/response + retry_sleep per cell. Serial peak concurrency reframed: lane count for reference, decision quantity = modelled post-batching contention. Stamp: engine regime × route × model id × system-prompt hash × diet regime — pooling across any axis value is banned (no-pooling enforced in aggregator code); prompt hash stamps (two-hash design): `system_template_sha256` over CORE_PACK‖SCHEMA template bytes exactly as assembled (lane-invariant — the pooling cell axis) plus `system_message_sha256` over core‖focus‖schema per lane (descriptive, alongside lane id); operator instruction excluded from both hashes by stated rule; stamped at prime-build/first response going forward, pre-stamp cohorts labelled hash-unavailable (`hash_unavailable`) and never pooled with stamped ones; diet regime carries a plateau sub-axis (`append_only` split by `DIET_RETAIN_MAX_BYTES` regime), lab rows derive `diet_regime` from the running binary digest via the recorded digest→regime table (unmapped digest = unsegmented), production captures segment by the dogfood upgrade instant (SHA + timestamp recorded in the report), never by merge instant; a cohort that cannot be regime-assigned is labelled unsegmented, never pooled. Gates (Jake ruling 2026-12-21): min-N = 20 runs per primary cell (descriptive floor 5; first-send floor 20 lane-runs; cache floor ≥100 measurable responses + coverage ≥0.50); CI-bound rule — pass requires the CI95 lower bound ≥ threshold, decline requires the CI95 upper < threshold, straddle ⇒ `unmeasurable:ci_straddle` (point-pass still printed); thresholds confirmed as **labelled priors** (batching expected-saving ≥10%; prefetch post-H1 tool-wall ≥15%; HPREP build iff prep fetch share ≥1% of round wall; HV material = verifier tail ≥20% of post-lane tail; H4 reopen ≥25%) with a {5,10,15,25}% sensitivity sweep printed per gate so a later derive-amendment reverses cleanly; under-min-N ⇒ unmeasurable, which blocks the dependent verdict and never passes it. | `tests/unit/` aggregator; report doc | M | Per-cell N table published **before** any verdict; coverage per cell; verdicts recorded once for PR-HPREP, PR-HV, PR-H1 (B3 on expected saving, not share), PR-HP (post-H1 re-gate), H2 — each build/arm/decline/unmeasurable; expiry rule applied (baselines straddling a prerequisite merge are delta-re-measured before default-on) |
| H0-TAP (ordered lab taps) | Ordered per-call taps: (lane, round, tool, path arg, duration ms) recorded at each executed call's serve point in call order, so lab executions reconstruct serial Σ wall, batch-size distribution, and joint batch×duration samples. Executed-only set: single-flight duplicates share their leader's row; inline errors and stubbed calls emit no row. Mechanics evidence only — taps never feed production gates directly. | loop-side sink in `src/review/engine/loop.rs` behind `run_finder_loop_with_taps` (production calls the `None`-sink `run_finder_loop_with` wrapper); `tests/eval/lab_taps_test.rs` harness over the delay seam (landed #937 @ `a804fa9f`) | S | Ordered rows reconstruct serial wall vs untapped control (pin); leakage pin (tap order is call order, not completion order); labelled mechanics in every consumer |
| PR-HPREP (prep fetch windows) | Chunked, index-ordered prep diff fetch: files fetch in index-ordered windows concurrently; cap decisions (skip/oversize/secret) replay serially by index per completed window before the next window launches; per-chunk cancel on deadline. Identical manifests/prime; subprocess-count delta (same total fetches, higher concurrency ≤ window) is an accepted, pinned behaviour change. | `src/review/engine/prep.rs`; tests | S | Manifest/prime byte-equality vs serial baseline; per-chunk cap replay pins (decision order = index order under staggered completion); max-concurrent-fetch pin ≤ window; monster-PR guard (500-file fixture wall no worse than serial ×1.1, pin); numeric gate from H0-AGG (confirmed labelled prior: <1% (CI upper) ⇒ decline — build cost small, bar correspondingly low) |
| PR-HV (verifier clusters) | Parallel verifier clusters (kept gated slice, Jake ruling 2026-12-21; provenance: added against the locked plan's non-goal by that ruling, numeric gate + deadline semantics here). Independent clusters verify concurrently, launch in cluster order, ≤K in flight (K pinned at build from H0 contention data). Reservation model: each launch reserves its planned-call bound × per-call bound from the cap pool before sending; settle draws the pool on overrun, later clusters shrink in order — overshoot beyond cap bounded by (K−1) × per-call bound by construction and pinned as such (exact-zero claim scoped to non-binding plans). Per-call blinding preserved (one cluster per call, no sibling leakage); deterministic gate unchanged (pure function of verified results, order restored before gating). Abort-on-first-terminal with sibling cancellation. | `src/review/engine/verifier.rs`; verifier/loop tests | M | Hard dependency: #835 landed first (deadline semantics), plus H0 tail verdict (materiality ≥20% of post-lane tail, confirmed labelled prior 2026-12-21). Pins: overshoot ≤ cap + (K−1)×per-call bound under staggered completions; blinding (no cross-cluster content in any call); byte-identity vs serial **scoped to non-binding cap/deadline** — divergence rule pinned (never-launched clusters emit budget rows in cluster order); abort cancels siblings (pin); assembly-vs-send share from H0-TAP cited before build |
| PR-H1 (Slice 1 core) | M4 execution-only batching, default-off behind the real config flag `auto_review.tool_batching` (proposed key shape, §Rollback). Independence = read-only tool set (tools with no writes or external effects; mutating/exec tools stay serial). Launch-prefix rule: calls launch in reply order as semaphore slots free; completion may reorder internally, results append strictly in call order (byte-identical served sequence given same results — normative; `paths_read` equality secondary pin). Single-flight dedupe key = (tool, canonical args); deduped calls count once (pin). Semaphore scope = concurrent tool subprocesses across all lanes of one run; owner = the run; value derived from H0 contention data (not asserted). Deadline/cancel at batch-launch granularity: in-flight calls run to per-call timeout or process kill at batch deadline; launched-unfinished at deadline become error rows in call order, never silently dropped. Per-tool delay seam (model-latency fake does not instrument tool execution). | `src/review/engine/loop.rs` execution block (seam trait outside `loop.rs` if the trait boundary requires); `tests/review/engine_loop_test.rs` | M | Batch wall < sum of per-tool delays; per-call error isolation; order preserved under staggered completion; dedupe single-flight pin (one execution, shared result); semaphore value cites H0 contention readout; deadline pin (launched-unfinished = error rows in order). Default-on is **not** this slice (see PR-H1-ON). If H0 shows median batch size 1, execution-only parallelism is at its ceiling and any emission nudge (≤3/turn prior) goes through a Slice 3 arm, never direct-to-production. Median tool-wall share ≥10% (B3 prior, J-4) is superseded as the gate by the H0 expected-saving estimator — share alone never gates |
| PR-H1-ARM (Slice 3 bootstrap) | Ablation arm + reporting bootstrap for batching: arm knob via `LoopBudgets` (lab-only knob, explicitly not the operator kill-switch), order-digest field (digest over ordered (tool, result-shape) sequence per reply) recorded on lab rows, ≥3 repeats, median+pooled+spread, retry/429 in denominators, Tier-G decision before any "win" claim. | `tests/eval/lab_soak_test.rs` arm; aggregator extension | M | Order-digest equality pin serial-vs-batched per reply; arm report carries counted-vs-billed split; emission-nudge arm (if any) promotes only on Tier-G + separate default-on decision, never from this bootstrap alone |
| PR-H1-ON (conditional default-on) | Flip `auto_review.tool_batching` default on. Opens only on H0 B3 verdict (expected saving ≥ threshold, J-4 labelled prior 10%) **and** a dogfood readout: population = dogfood runs in the window after PR-H1 merges, statistic = median expected-saving estimator with order-digest mismatch count = 0 and per-call error isolation on accrued runs, min-n = 20 (Jake ruling 2026-12-21). | config default; readout record | S | Readout attached (saving estimate + CI, digest mismatches, error isolation); below threshold the default-off stands. Rollback = flag flip only |
| PR-H1b-C2C3 (hunk fetch + pairing) | Scoped tools C2/C3, custom in-process only (no stock binaries): C2 hunk-anchored fetch on existing validated read paths (anchor = file + line range from the finding citation; stub text states anchor + byte count and directs to full fetch); C3 test-pairing lookup (deterministic path-transformation pairing over the run's file list — same-directory and test-prefix/suffix conventions enumerated in the build; function of the path list only). Cap/deny contract: path validation and secret filtering run **before** serve (deny-before-serve pins); at most one new model-visible tool name across C2/C3. Prime impact: stubs name the anchored hunk, prime bytes unchanged for unanchored files. | `src/review/engine/tools.rs`; tests | M | Deny pins (foreign path, secret-bearing span, out-of-range anchor all refuse before serve); deterministic pairing pins incl. no-pair case; replay A/B on #246-shape cases (#246 = the cross-file test-read case shape; corpus pinned by issue link at build) under Slice 3 discipline. Ships behind PR-H1 (prime ordering landed). Arm-win promotion: Tier-G verdict before any behaviour claim |
| PR-H1b-C1 (search bundle) | C1 multi-pattern search bundle: one call, patterns array; shared cumulative byte cap (= existing search cumulative cap, not a new number) plus per-pattern sub-caps = shared ÷ pattern count (dynamic, stated normative); withheld breakdowns: per-pattern withheld counts are **not** returned (aggregated secret counts are an existence oracle) — one total withheld count with reason code only. "~3-pattern" is an arm variable (live arm matrix spans 1–5 patterns), not normative. | `src/review/engine/tools.rs`; tests | M | Secret-heavy fixture pin (withheld totals only, no per-pattern breakdown in result shape); C1 measured against sequential search in a live paired arm; inconclusive arm ⇒ ships default-off behind its flag (§Rollback) |
| PR-HP-SHADOW (shadow economics) | Lab-execution shadow (captures hold no read sequence/durations, so capture-rescore is invalid here): ordered H0-TAP executions with a predictor proposing future reads (targets: C3 pairing candidates, files named in the current read); temporal scoring (predict at t, score only hits consumed after t; leakage pin). Economics over named tap fields: net = Σ hits' hidden ms − Σ misses' wasted ms − predictor cost; wasted-fetch cost priced at **contended** wall against the post-H1 batched baseline, not serial wall. Hit accounting: hits consumed via the result cache, counted and `paths_read`-visible; discarded predictions (misses/evictions) never enter history, prompts, or gates — that scoping, not "never consumed", is the invariant. | `tests/eval/` shadow harness over H0-TAP; predictor prototype test-side | M | Verdict record (build/decline) — no runtime in this slice. Pre-H1 numbers admissible only as a labelled upper-bound screen; the build gate re-evaluates post-H1 |
| PR-HP (runtime, conditional) | Speculative prefetch seam, default-off behind `auto_review.prefetch` (proposed key, §Rollback). Opens only if H0-AGG re-gate passes post-H1 (tool-wall share of round wall ≥15%, confirmed labelled prior 2026-12-21) **and** PR-HP-SHADOW economics positive on the batched baseline. Stacks on PR-H1b (C3 targets); if H1b-C2C3 declines, HP targets shrink to current-read names only and the gate re-evaluates before build. Prefetch traverses the same validated read paths as demand reads in both regimes (host tools in-process, worker tools under OCI); predictor decisions logged identically per regime. | predictor + prefetch seam (demand reads unchanged); tests | M | Pins: discarded predictions absent from messages/history/gate inputs; hits counted + `paths_read`-visible; no widened path surface; wasted-fetch budget reported per run |
| PR-H5a (capture provenance) | CaptureRecord additive fields `worker_binary_sha256` + `image_digest` (serde-default). Stamper per regime: in-process, the daemon stamps its own binary digest at capture persist; under OCI, the worker stamps its own binary digest into the result envelope and the host persists envelope value + the acquired image digest from runtime inspection (configured pin vs acquired digest are distinct fields conceptually; either may be absent, absence encodes `null`, never a guess). Schema policy (Jake ruling 2026-12-21): one bump, `CAPTURE_SCHEMA_VERSION` 14→15, carrying all Phase 4 capture echoes in this single bump — additive serde-default only; rename/retype would bump again and is out of scope. The old-unreadable loss window on rollback is identical to no-bump (`deny_unknown_fields`); it is owned by the runbook, not by avoiding the bump. Old host vs new worker decode behaviour pinned, not assumed. Partial captures (worker died mid-run) carry-mechanism: fields present-or-absent per above, never fabricated. **Full-H5a erratum** (rulings #860 D0–D6, recorded 2026-12-21; landed #938 @ `7f863059`): a further single bump 15→16 adds `image_repo_digest` (selected from `NormalizedImage.repo_digests` by case-insensitive suffix over the configured pin, repo-part preference, never fabricated), `image_pin_digest` (the configured pin's `sha256:<manifest>` half), and host-stamped `execution_regime` ∈ {`in_process`, `oci_binary`} (stamped at the persist seams, present-wins; the worker-stamped `worker_binary_sha256` is still never overwritten). `image_digest` keeps its v15 meaning (the acquired `NormalizedImage.id`). All three are shape-checked at intake (malformed = rejection). The H0 aggregator consumes the stamps test-side (provenance cross-tab, straddle exclusion) in the same PR. | capture persist seam; `src/executor/oci_tail.rs` envelope validation; tests | M | Old rows decode both sides (capture + lab separately scoped pins); dogfood proof per regime (stamped digest == independently computed digest of the running artifact); v14→v15 loss-window behaviour pinned (forward-schema persist-skip on skew + OCI exact-equality refusal both directions; SCHEMA stamp never deleted by code); v15→v16 likewise (17-into-16 and 15-into-16 envelope refusal, v15 rows decode with the new fields absent, v15 capture dir upserts under the v16 binary with stamps retained — E28 pins); per-regime dogfood proof on live captures still owed (#860, ops-owned) |
| PR-H5b (lab seam + UA pin) | Lab-envelope fields only: `exec_outcome`, `exec_exit_code`, `exec_duration_ms`, stdout/stderr sha256 over scrubbed text + scrubbed byte length (scrubbers: `scrub_capture_host_side` lineage in `src/executor/oci_tail.rs` and its in-process persist counterpart; raw lengths never persisted), `image_digest` (null under in-process lab), named `phase_timings_ms` keys = {prep_ms, finder_ms, verifier_ms, synth_ms} (no free-form map; never B3 evidence). User-Agent enumeration pin: the pin enumerates client construction sites by construction-site registry (every `reqwest::Client` builder site carrying `user_agent`) — enumeration method is the registry, maintained at each new client site; A1b's checks client is enumerated from day one. | lab envelope (soak rows); client construction sites; tests | S | Old lab rows decode; digests only, never raw output; registry pin fails on an unregistered construction site (fixture pin) |
| H2 (Slice 2) | Decision gate, redesign-or-decline: the original spawn-sequencing premise is false by geometry (B1) — lane focus sits second in the system message, before schema and prime, so sequencing warms only the ~4.2KB core pack, never the 65–235k-token prime. Trigger statistic = H0 first-send split (lane-1 vs later-lane `cache_read` delta over measurable cells); trigger (Jake ruling 2026-12-21) = Δ CI95 lower bound > 0 AND point Δ ≥10% of the lane-0 median first-send `cache_read`. Shapes that remain: (i) prompt-restructure arm (lane focus after schema, or explicit `cache_control` markers — none exist in `src/llm/` today) behind ablation, live stratified gate only (fakes cannot measure provider prefix cache), warm wait bounded by min(derived bound, remaining/4) where remaining = absolute deadline − elapsed at fan-out, charged against lane 1 inside the shared deadline (never extends it); abort thresholds: skip wait when derived delta < trigger threshold, lane-skip/partial-verdict abort readout recorded; per-route fallback: routes without `cache_control` support (BYOK-blind legs) use sequencing only or decline per route; or (ii) recorded decline-by-geometry on H0 numbers. Warm-wait bound derives from H0 data, never a guessed constant. **Decision recorded 2026-12-21: declined.** On the formal #925-cohort run (#925 comment 7923030609): Δ = 0 tok, CI95 [−128, 0], against the 179.2 tok threshold (10% of the lane-0 median first-send `cache_read` of 1792 tok; the trigger also requires CI95 lower > 0) — not met on either leg. Issue record: #868 comment 7924441193. Reopen trigger: a later cohort with ΔCI95 lower > 0 AND Δ ≥ 10% of lane-0 median first-send `cache_read`. Core-pack tokens were not supplied to the formal run (reference input only; it does not enter the Δ trigger). No prompt, cache-control, or behaviour change ships under this decision. | arm: `finder.rs` prompt assembly + `mod.rs` fan-out; decline: spec record only | — | Decision recorded with H0 split first-send numbers + the threshold used attached; no build without the arm verdict |
| H4 (Slice 4 / M3) | **Closed declined-by-default.** The term has no agreed definition (candidates ranked in the locked plan; budget-discount reading rejected as double-counting). No PR unless the reopen trigger fires. Reopen trigger (numeric, named pinner): H0-TAP measures a candidate shape ≥25% of round wall (locked-plan prior, confirmed labelled prior 2026-12-21; 10–25% grey zone is informative only) **and** Jake pins the term definition; both recorded. The decline then carries the H0 numbers as its record. | spec record only | — | Decline stands unless the numeric trigger and the pinned definition are both recorded |

Slice 3 discipline applies to every H claim (PR-H1-ARM
carries its bootstrap; later slices extend the aggregator, not
the format): mechanics claims from lab fakes, behaviour
claims from live paired replay only; ≥3 repeats per case,
median + pooled with spread, counted-vs-billed split,
retry/429 in every denominator, Tier-G decision before any
"win" is claimed; control re-runs on model change (model
drift expires baselines).

#### Amendments vs the locked plan (provenance)

Added by later rulings (authority/date): PR-HPREP, PR-HV,
PR-HP candidate slices (Jake inclusion ruling, 2026-12-20;
PR-HV reaffirmed 2026-12-21); H0-ECHO visibility amendment
(this elaboration, §Non-goals); PR-A0-IMPORT conditional
slice (X0 rule in this section).

Dropped-or-declined items from the locked plan, dispositioned
here rather than silently: per-step rollbacks — **restored**
(§Rollback below); H1b/H2 kill-switches — **restored** as
real config flags (§Rollback); partial-batch rule —
**restored** as PR-H1's launch-prefix/deadline semantics;
slow-lane pin — declined for Phase 4 (no slow-lane shape in
the slices above; revisit at Phase 5 gate); C4/C5/C6
non-goals of the locked plan — recorded declined for
Phase 4, revisit at Phase 5 scoping; apt pins +
`git --version` assert — owed to the deploy runbook below
(image steps pending the OCI addendum, not dropped);
seed-`file_diff` memo — declined for Phase 4 (visible home:
cross-generation memo bullet in Open questions); diet A/B
arms — declined as separate arms (covered by the diet-regime
axis + plateau sub-axis in H0-AGG); R49 shared-cache scope —
ruled (Non-goals).

#### Track X — records, not builds

- **X0 R08 backend decision.** X0 blocks PR-A1 merge, not
  drafting; if SQLite-primary, import slice PR-A0-IMPORT
  lands before PR-A1's state field; if JSON-primary, PR-A1
  lands directly. Live state today is hybrid (operator
  probe 2026-12-21: JSON-primary operative queue/state,
  SQLite partial for OCI runs/leases) — the formal record
  is still owed at probe-P8 close.
  Recorded via `caduceus status` (probe P8) on the decision
  log (R08 row) with a link from the Phase 4 owning issue
  (#778). A1/H0 drafting is unaffected and may proceed ahead
  of the record.
- **X1 Webhook held-note.** Webhooks stay out of 3.0.0 under
  R49 (ruling 2026-12-20). The log-only receiver spike (#836)
  is held draft as feasibility evidence — home: draft PR
  branch `cursor/webhook-receiver-spike-bf3b`, owner bf3b
  lane, expiry Phase 6 scoping. Revisit at Phase 6 scoping
  with poll-only (120s) as the standing mechanism until then.
  No Phase 4 wiring slice exists for X1.

### Check lifecycle (R26)

**Enablement (Jake ruling 2026-12-21): Track A is on by
default behind a real operator flag**, proposed key
`auto_review.checks_enabled` (bool, default `true`; shape
follows `show_spend`/`publication_mode`), scoped to the
daemon config and **independent of `publication_mode`**
(sticky governs comments; checks govern the Check Run).
Flag off ⇒ no creates; in-flight runs complete-or-supersede
per the table below, plus a startup orphan sweep
(list-adopt stale `running` rows, then complete-as-superseded
or resume per table; sweep supersede-completes carry
successor=None unless the successor row is already
persisted, in which case PR-A1c supplies its head SHA).

Local states (persisted per installation+PR in PR-A1a
fields — installation derived from repository owner; a
dedicated column lands additively only if a second
installation per owner ever exists): `queued` (intent persisted, no GitHub object yet —
supersession here is local-only, no PATCH) → `running`
(created `in_progress` upstream) → `completed` (conclusion
published); `superseded` is terminal from `queued` or
`running`. `abandoned` is a further local terminal state
(terminal-for-lane: 403/422/budget-exhausted/second-404 —
the lane abandons this run, publication fields freeze
byte-equal thereafter, sticky unaffected; distinct from
both `completed` and `superseded`). A run never stays `in_progress` upstream forever:
every `running` state a successor orphans is completed
upstream as superseded before the successor creates; a
`queued` orphan is superseded locally only (no GitHub
object exists pre-create, no PATCH). `check_run_id` absent (pre-A1a rows) decodes to
queued-equivalent (never-started); `queued` (intent recorded,
not yet created) is distinguished from never-started only
where the table needs it.

Create contract: `name=caduceus-review` (pinned; also the
self-exclusion key — see below), `head_sha=<review head
SHA>`; before any blind create, list-adopt recovery runs
(list checks for the head SHA filtered by app+name, adopt a
non-completed run if one exists); the returned id is
persisted before any further publish step, and a persist
failure defers to list-adopt on the next tick. **Create
timing decided: at finalize-begin** — the Check Run represents
the review outcome, so creating at publish time avoids
orphan runs for claims that never reach finalize, and keeps
`queued` a local-only intent. Execution failures before
finalize mint no run; the error-terminal path is the sticky
lane's existing failure surface.

Conclusion mapping (normative; values ruled by Jake
2026-12-21 (J-1), R25 exception dated in the decision log):

| Outcome | GitHub status | Conclusion | Title shape |
|---|---|---|---|
| Pass, no warnings | `completed` | `success` | `Pass — 0 findings` |
| Pass with warnings | `completed` | `neutral` (ruled 2026-12-21; R25 exception) | `Pass with warnings — N finding(s)` |
| Fail (any Fail verdict present, incl. partial) | `completed` | `failure` (hard rule: partial never overrides Fail) | `Fail — N blocking finding(s)` |
| Partial verdict, no Fail | `completed` | `neutral` (inherits the Warn value explicitly, ruled 2026-12-21; never overrides Fail ⇒ `failure`) | `Partial — <verdict word>` |
| Degraded run (fallback-produced verdict) | `completed` | `neutral` (ruled 2026-12-21) | `Degraded — <verdict word>` |
| Provisional (pre-verification) | `in_progress` (no conclusion yet) | — | `Review in progress` |
| Execution error (no verdict produced) | `completed` | `failure` (ruled 2026-12-21) | `Error — review did not complete` |
| Skipped (nothing to review / lane no-op) | `completed` | `neutral` (R25) | `Skipped` |
| Superseded (queued, pre-create) | no GitHub object | — (local-only) | — |
| Operator-cancelled (queued, pre-create) | no GitHub object | — (local-only terminal) | — |
| Superseded (running) | `completed` via PATCH | `neutral` (ruled 2026-12-21; `cancelled` rejected — admission-poisoning under today's classifier, probe P6), output names supersession + successor head SHA | `Superseded` |
| Operator-cancelled running run | `completed` via PATCH | `cancelled` (minted only here) | `Cancelled` |
| Publish begins past absolute deadline | `completed` via PATCH/create-fail path | `timed_out` (minted only here; from `queued` this is create-first then complete — a created-then-timed-out run is the honest record, not a silent local drop) | `Timed out` |

Reachability (create-at-finalize-begin): every row above fires
at or after finalize-begin except the two queued rows (Superseded
pre-create, Operator-cancelled pre-create), which are local-only
terminals by construction; the deadline row creates from
`queued` then completes `timed_out`. The Execution-error row
fires only when the error outcome is constructed at
finalize-begin or later — pre-finalize execution failures mint
no run (create contract) and stay on the sticky error surface.

No conclusion-only aggregation: no gate, denominator, or
count ever aggregates on conclusion alone — Warn vs
Degraded vs Skipped vs Superseded are distinguished by
title + summary first line only (all four may share
`neutral`). Outcome derivation (the partial predicate;
warning/blocking counts) is PR-A1c's, from existing signals
(`is_provisional`, `degraded_reason`, severities); the FSM
takes constructed outcomes — those derivation definitions
are owed at A1c build, and a wrong derivation mislabels
rows even with a correct FSM.

Title length discipline: ≤255 chars, truncated from the
findings tail with the count preserved. Timestamps echo the
server-returned `started_at`/`completed_at` verbatim; nothing
synthesizes timestamps client-side.

Error taxonomy and retry budget (replaces bare "bounded
retry"): retryable = 429/5xx/transport, honouring
`Retry-After`; terminal-for-lane (⇒ local `abandoned`) = 403 (checks lane disables
until config/probe fix; sticky unaffected), 422 validation
(logged, lane abandons this run); 401 = one retry after token
refresh per tick sequence (R29 POST-vs-PATCH interaction).
POST retries occur **only** behind adoption-proves-absence
(list-adopt returns no run for name+head_sha). PATCH/GET
retries bounded likewise. Budget per publish sequence:
3 attempts, backoff 1s/4s/15s honouring `Retry-After` (cap
60s), summed across layers — retries never nest multiplicatively
across create→complete. Sticky-first ordering: lane errors
never propagate into sticky backoff. Transient rows: update/
complete 404 ⇒ list-adopt once, then recreate once, else
terminal-for-lane; PR closed/merged or force-push (head_sha
mismatch) ⇒ supersede-complete prior on next sweep;
supersede-publish failure ⇒ retry next tick inside the same
budget; create-failure classes above apply at create; daemon
restart ⇒ startup orphan sweep (above).

Re-run button (provisional pending spike P2 — adopted
default, revisable by readout): poll-watch only — the
GitHub re-run button is **not** supported (do-not-use
runbook line); supersession happens by new review.
Poll-watch must detect completed→queued regression from
the first PR-A1c tick (queued-regression detection
requirement), or a re-requested run zombies
in_progress→stale. Fork/static gates (provisional pending
P3/P1): checks lane disabled under static auth; fork PRs
sticky-only until probe P3 proves base-repo create (201) —
P3-proxy evidence never lifts the fork gate. PR-A1c dogfood
enablement is gated on P1/P2 readout (permissions +
lifecycle); J-8 postures stay labelled provisional in spec
and runbook until the spike reports.

Render contract (PR-A1c/PR-A2): summary template =
verdict line, findings section in sticky order (collapsed
per sticky rules), spend footer when `show_spend` on.
Per-field cap 65,535 UTF-8 bytes (`summary` and `text`
each); footer reserve from day one (PR-A1c reserves the
rendered footer budget; 0 when `show_spend` off and no meta);
over-cap priority: verdict + footer preserved, findings
truncated first with marker. No `annotations` field is sent
(shape pin). Voice-gate channel `Custom(65535)` reuses the
sticky redaction/neutralisation helpers (`neutralise_model_text`
lineage, `src/review/sticky_comment.rs`). Maximal multibyte
fixture is mandatory — ASCII-only fixtures prove nothing
about a byte cap.

Self-exclusion: the admission rollup ignores latest runs
with app = own App slug **and** name = `caduceus-review`
(reader carries app/name fields — PR-A1c extends the
ci_status reader). Required-vs-advisory posture (Jake ruling
2026-12-21): **advisory** (not a required check). Any flip
to required is gated on probe P4 readout, never on assumed
`neutral`-passes semantics. Rerun-after-Fail: own `failure`/`in_progress` ignored
by the rollup (admitted, not CI-rejected); another app's
`failure` still rejects. Pinned standalone in PR-A1c.

Invariants: at most one non-completed check per PR at a
time; publish failure never fails the review itself — the
sticky path remains the fallback surface.

### Rollback and kill-switches

Every slice below names a real config flag where one exists;
"arm knob" means a `LoopBudgets` lab parameter and is never
described as a kill-switch.

- PR-A0-IMPORT: rollback = restore pre-import store snapshot
  (runbook); no flag.
- PR-A1a/A1b: no behaviour flag (no publishes yet); revert is
  code-only.
- PR-A1c: `auto_review.checks_enabled` (proposed, default on);
  off = no creates + complete/supersede sweep. Rollback of
  the slice = flag off, then code revert.
- PR-A2: existing `auto_review.show_spend` governs footer
  presence in both surfaces.
- H0-ECHO/H0-AGG/H0-TAP: rollback = revert (visibility only;
  additive fields decode-safely under the prior binary only
  where `deny_unknown_fields` permits — see runbook
  capture-loss window).
- PR-HPREP: no flag (behaviour-identical output); rollback =
  revert.
- PR-HV: `auto_review.verifier_parallel` (proposed, default
  off); off = serial verification. Rollback = flag off.
- PR-H1/PR-H1-ON: `auto_review.tool_batching` (proposed,
  default off, flipped by PR-H1-ON); rollback = flag off.
  The Slice 3 arm knob stays lab-only.
- PR-H1b-C2C3: scoped-tools footprint under existing tool
  gating; rollback = revert (tools are additive surface).
- PR-H1b-C1: `auto_review.scoped_tools` (proposed, default
  off); inconclusive arm ships off. Rollback = flag off.
- PR-HP-SHADOW: no runtime, nothing to roll back.
- PR-HP: `auto_review.prefetch` (proposed, default off);
  rollback = flag off.
- PR-H5a/H5b: no flag (visibility/provenance); rollback =
  revert, subject to the runbook capture-loss window.
- H2 arm (if redesign): its own flag proposed at arm build,
  default off; decline path has nothing to roll back.

### Deploy and rollback runbook hooks

Phase 4 acceptance is not deploy-free. The deploy runbook
(owed document: `docs(ops)` Phase 4 dogfood deploy and
rollback runbook) carries, and this section pins by
reference: stop daemon → drain/abandon readback (in-flight
claims dispositioned, never edited in state directly) →
snapshot (config + state store copy set per existing
snapshot contents, mode 0600, retained until the rollback
window closes) → pin both artifacts (daemon binary SHA +
worker image digest recorded before start) → start →
verify first capture **and** first Check Run readback.
Rollback triggers are named in the runbook before deploy,
not invented during an incident. JSON and SQLite branches
are separate runbook paths (X0 outcome decides which is
live). Capture-loss window on rollback, stated plainly:
captures written by a newer binary may fail to decode under
an older binary (`deny_unknown_fields` + schema-version
rejection) — on rollback such captures are retained
unreadable, not deleted, and the loss is reported, never
silent. Image-specific steps are owed to the runbook's
image section (apt pins + `git --version` assert live there).

### Acceptance (phase)

Phase 4 closes when: (i) dogfood Check Runs publish with
wiremock/tick pins proving every §Check-lifecycle cell plus
one dogfood happy-path create→complete readback and one
supersession verified by API readback (id, conclusion,
head SHA all match); the cost footer renders within cap
(PR-A2); (ii) the H0 report is published with a recorded
verdict — build, arm, redesign, decline, or unmeasurable —
for every gate owner exactly once: PR-HPREP, PR-HV, PR-H1
(B3), PR-H1b (ship-or-decline per tool), PR-HP-SHADOW/PR-HP,
H2, H4, each on its measurement; (iii) H5a/H5b fields are
proven on dogfood captures per regime (stamped digest ==
independently computed digest); (iv) candidate slices
PR-HPREP/PR-HV/PR-HP each carry their recorded verdicts;
(v) X0 is recorded on the R08 row with its owning-issue
link; (vi) the Q1/Q2 rulings spelled out — Q1 webhook
stay-out under R49 (X1 held-note) and Q2 summary-only
annotations under the R23 extension — stand in the decision
log. **All-decline rule:** Individual slices may each decline on
evidence, but the phase does not close all-decline: Track A
publishing (the Goal) must land or be formally declined by a
recorded Jake ruling, and a Train H close with every slice
declined additionally requires the H0 report's reasons plus
an explicit close-gate acceptance. No claim in the phase
record exceeds its lab/Tier-G evidence.

### Open values and later gates

Ruled values (Jake, 2026-12-21; normative above): **J-1**
Warn→`neutral` (R25 dated exception; Partial inherits),
Degraded→`neutral`, Execution-error→`failure`,
Superseded→`neutral`, posture **advisory** (required-flip
gated on probe P4 readout, no conclusion-only aggregation);
**J-4** min-N=20/cell, CI-bound rule (pass CI95 lower ≥
threshold, decline CI95 upper < threshold, straddle
`unmeasurable:ci_straddle`), priors 10/15/1/20/25% confirmed
as labelled priors with sensitivity sweep, H2 trigger
CI95 lower>0 AND Δ≥10% of lane-0 median; **J-6** H1
decoupled from diet gates (expiry rule covers denominators),
census 14d×≥10 with the thin-census mitigation below,
per-lever replay recording (no blanket GO — cap per lever at
build, or recorded zero-spend equivalence per lever);
**J-7** single bump CAPTURE_SCHEMA_VERSION 14→15,
`retry_sleep_ms` in the sanction, `route_class` closed set
only, two-hash template stamps, `Option`+skip stage ms with
the Some(0)-echoed presence baseline; **J-8 provisional**
pending spike P2/P3/P4 (poll-watch only + queued-regression
detection, forks sticky-only until P3 proves 201, checks
disabled under static auth, PR-A1c dogfood enablement gated
on P1/P2 readout). Genuinely still open: only the probe
readouts themselves (P1–P8/H-P1…H-P4), the PR-A1c outcome-
derivation definitions (Check lifecycle above), the formal X0 record at
P8 close, and the M3 term definition if the H4 trigger ever
fires.

- Annotations: revives only on explicit rescind of the
  summary-only ruling (R23 extension); minimal-set ergonomics
  measured then.
- Webhooks: Phase 6 home decision; spike #836 held as
  evidence (home/expiry in Track X).
- M3: reopens only on the H4 numeric trigger + Jake-pinned
  term definition.
- Bake (term retired): the census window replaces it —
  14 days × ≥10 dogfood PRs post-flip (Jake ruling
  2026-12-21), census owner = dogfood watch, method = API
  census of bot stickies per PR, reporting population
  observed + duplicate count. #708's trigger fires on a
  census finding duplicates (then build). Close-as-
  not-triggered fires **only** if ≥10 PRs actually accrued
  with zero duplicate findings; below 10 PRs the window
  extends or closes explicitly as
  `unmeasurable:thin_census`, never as not-triggered. #708
  neither blocks nor is required by Phase 4 close unless its
  trigger fires.
- Cross-generation memo (deferred, visible home): parked;
  trigger = H0 duplication measurement in Track H evidence;
  linked from #748; a follow-up issue is cut at Phase 4
  close if triggered. Parking is correct; invisibility would
  be the defect.
- Phase 5 fills the H5b LabResult seam (`exec_*` fields) —
  no schema surgery owed there if this phase lands as
  specified.
- R08 migration (if X0 lands SQLite): PR-A0-IMPORT precedes
  PR-A1a's state fields (X0 rule above); sequencing recorded
  at X0.

---
## Phase 5 — OCI verification lab

Status: **Parked — lab execution dormant** (Jake pivot
2026-12-22 Europe/London, superseding the elaboration rulings of
2026-12-21 where they conflict — see Decision-log amendments).
Goal (parked): the trusted verification lab below was designed to
run target test suites and deterministic repro inside OCI
containment, returning only a validated envelope, so findings
could be checked against executed evidence — without ever
executing PR-head-supplied commands, credentials, or state.
**While parked, no lab execution runs in the daemon, and the
canonical execution config is GitHub Actions, not daemon
config:** execution — on revival, and for the optional R37
attribution route — is a base-supplied GitHub Actions workflow
running jobs in digest-pinned stock GitHub runner/container
images by default (bespoke `caduceus-lab` image only if Q3
ticks publish-anyway, §5); Caduceus consumes check-run
evidence and executes nothing itself for lab purposes. The daemon `lab:` profile
schema (L2) and two-phase dispatcher (L3) are dormant and
superseded as the canonical path by this framing. Revival
requires a recorded Jake ruling re-arming the entry gate
(§ Entry gate); until then Track L acceptance is the dormant
state itself (§ Acceptance), not a live golden-path run.

Terms used in this section (first-use definitions): a **lab
profile** is daemon-config-owned per-repo lab configuration (image,
setup/test commands, resource ceilings, effort) — dormant while
parked, superseded as execution config by Actions workflows;
**two-phase
dispatch** is setup (network) → test (offline) → optional
repro@base — dormant branch-only, superseded as canonical
dispatch by Actions base+head jobs; **LabResult** is the versioned lab envelope returned
through the validated envelope path — dormant, and under the
Actions framing check-run evidence is consumed natively
instead; the **golden path** is the one
named private-client PHP client pinned as the v1 verification
target. **Parked/dormant** means merged substrate with no runtime
consumer: profiles may validate at load, but no dispatch is wired,
no LabResult is produced by runtime paths, and no lab image is
published unless separately ruled. The verification lab is distinct from the L2 soak
programme (`lab_soak_test.rs` arms measure engine priority
ordering; the lab runs target tests/repro).

### Non-goals (Phase 5)

- PR-head-supplied lab commands, ever (R32). Lab commands, images,
  and profiles come from daemon config only.
- Single-phase lab dispatch (R34 dropped it), shared lab cache or
  cache mounts v1 (R35), private-dependency resolution v1 (R40).
- GitHub credentials or daemon state inside lab containers; results
  return only via the validated envelope path.
- Unbounded lab spend: if spend or the golden-path client cannot be
  bounded, the phase defers with reasons recorded (#780 gate
  criteria) rather than landing unbounded execution (Entry gate).
- Prompt-text, verdict, or gate-band changes outside existing
  gated arms (Phase 4 non-goal carried forward).

### Frozen facts (verified at `ae70fd2c` at this gate)

- Lab substrate merged dormant (park, 2026-12-22): `caduceus-lab`
  image assets + publish job (#927, #942), daemon lab profiles
  incl. `lab_fork_policy` (#928, #943), and the `LabResult`
  envelope incl. `phase_timings_ms` / `exec_*` fields (#930,
  #944) are on main. Two-phase dispatch (L3) exists only on
  its rebased builder branch (`cursor/lab929-rebase-e1a1`, PR
  #945 draft) and is unwired; its single end-state sequence is
  park-comment → close-not-planned → branch deletion at removal
  (§3). Canonical execution config
  while parked is GitHub Actions (workflow + digest-pinned
  container image; Caduceus consumes check-run evidence,
  executes nothing itself) — the daemon profile/dispatcher
  substrate is dormant and superseded as the canonical path.
- Minimal H5a provenance stamps landed (`4affe543`):
  assembling-process `worker_binary_sha256` + acquired
  `image_digest`; `CAPTURE_SCHEMA_VERSION = 15`. Full H5a landed
  via #938 (`7f863059`): `CAPTURE_SCHEMA_VERSION = 16`, adding
  `image_repo_digest`, `image_pin_digest`, and `execution_regime`
  (see the PR-H5a row erratum).
- `auto_review.tool_batching` defaults `false`; the batching core
  (#861, `02aea401`) is merged dormant; its verdict/switch-on tail
  is #925.
- Phase 4 tails retagged phase-5 at wrap-up: #854, #858, #860,
  #862–#868, #871, #925, plus the #851 probe exception. Phase 5
  inherits these tails; it does not start clean.
- Tags stop at `v2.3.0`: no `v*` release tag exists for #857/#705
  to publish against.

### Decision-log amendments (applied by this elaboration)

- R33 ruled: separate deny-by-default `lab_fork_policy`
  (decide-at-5.2 note closed).
- R36 Accepted 2026-12-21; **parked 2026-12-22**: per-profile
  daemon-config default stands (config-only, inert); allowlisted
  rerun raise to `high` (L6) not built while dormant — under the
  Actions framing there is no daemon effort consumer, so any
  future effort echo would ride workflow/check-run output, not
  daemon allowlist machinery. Revival re-ratifies.
- R38 Accepted 2026-12-21; **parked 2026-12-22**: `caduceus-lab`
  image + CI merged dormant; amd64-only + digest-pin stand.
  Publish at `v3.0.0` is tick-dependent (Q3): stock
  digest-pinned runner/container images are the default
  Actions image source, so the bespoke publish is an optional
  enhancement Jake ticks publish-anyway for; otherwise the
  image assets are removal candidates with the substrate
  (RPL-9).
- R32/R34/R35/R37/R39/R40 ratified unchanged; elaborated in the
  Decision register below.
- #780 prerequisite correction: the dedicated
  `CADUCEUS_WORKER_LLM_API_KEY` item is superseded by #817
  one-key reuse (`33d8c22`) — no mint required unless key
  isolation is wanted. R45 closed earlier (Phase 2.5 D5,
  `fd48cac`).

### Entry gate

No Track L build slice opens until its row holds. Ruled in
principle means the shape is decided and only the named value is
outstanding; unbounded execution stays excluded until values land.
**While parked (2026-12-22) this gate is frozen:** no Track L
slice opens and no row is pursued until a revival ruling re-arms
it in order (E4 name, then the E7 lab leg).

| # | Criterion | Status |
|---|---|---|
| E1 | Elaboration accepted into this living spec (Jake tick) | **Met by ruling** (2026-12-21 Europe/London; this section lands it) |
| E2 | #743 flip soaked: ≥3 clean post-fix admissions, rollback rehearsal record, #703 conditions dispositioned | **Met except #703 leg** — soak + rehearsal legs met 2026-12-21 (sign-off on #743); #703 conditions disposition carried, not verified in this amendment; gate retired by the park regardless |
| E3 | Spend bounds: per-phase walls/ceilings per lab run bounding worst-case cost | **Met** — setup 600 s / test 1800 s / repro 1800 s per lab run, no global cap; required at load with no invented defaults beyond these (recorded on #928 comment 7924499782, 2026-12-21 Europe/London) |
| E4 | Golden-path client pinned by name | **Parked** — client named (`Barkway-app/app`) but golden path parked; name no longer owed/worked while dormant, re-used or re-named only on revival |
| E5 | R33 fork-lab policy ruled | **Met** — separate deny-by-default `lab_fork_policy` |
| E6 | H5b lab-envelope seam fields exist to fill | **Met (fields)** — L4 landed the envelope (#944); the dispatch fill remains unbuilt and is deferred to revival |
| E7 | GHCR publish path live with a real digest for the lab substrate | **Split by the park** — worker leg unchanged (review-reference `v3` live; canonical publish at release tag — TODO(JAKE): tag string); lab leg tick-dependent: `caduceus-lab` unpublished at `v3.0.0` unless Jake ticks publish-anyway for Actions consumption, otherwise deferred to revival |

#780 prerequisites, re-read: (1) GHCR path — met for the
review-reference image only; canonical `caduceus-worker` publish
(#705) still owed at the tag; `caduceus-lab` publish parked
2026-12-22 (not at `v3.0.0`). (2) Dedicated worker key —
superseded by #817 one-key reuse (`33d8c22`); no equal-at-load
refusal when unset; no mint required unless isolation is wanted.
(3) #743 flip completed 2026-12-20 and soaked — flip done,
soak/rollback close-out open (E2).

### Steps — tracks

Drafting runs wide in parallel; merge and cargo gates are
serialized (one cargo-family invocation at a time; AGENTS.md gate
at every slice). Conditional slices open no PR until their verdict
records. Track L is the lab proper (#780); Track H-tail is the
Phase 4 Train H cohort retagged at wrap-up (spec home: Phase 4
Train H table); Track P is publish/proof.

#### Track L — lab proper (#780)

| Step | What | Where | Size | Acceptance |
|---|---|---|---|---|
| L0 (landed by this section) | This elaboration: objectives, entry gate, slices, register, sequencing, revisits | `docs/architecture/caduceus-3.md` | S | Ruled text matches #780/#857/#705/#858/#925/#743/#851 decision records; TODO(JAKE) values explicit at landing, none invented (E3 since filled from #928 comment 7924499782; E4/E7 lab leg parked 2026-12-22, worker leg tag string still owed) |
| L1 — PHP lab image (**merged dormant**) | `caduceus-lab` amd64-only v1: PHP runtime + Composer + git on a pinned base digest, digest-pinned, pull-policy reuse (R38); publish job coded in the release workflow (annotations per #857 pattern); publish at `v3.0.0` tick-dependent (Q3) — stock digest-pinned runner/container images are the default Actions image source, so bespoke publish is an optional enhancement Jake ticks publish-anyway for, otherwise these assets are removal candidates under Q6/RPL-9; no private-repo credentials in image (R40) | lab image assets + release workflow; contract test | M | Dormant acceptance met: entrypoint/user/env contract pins pass in CI; plain `docker push` documented non-canonical. Deferred to revival (or to the tag, if Q3 ticks publish-anyway): clean-store pull of the published digest; annotation assert at first tagged publish |
| L2 — Daemon lab profiles (**merged dormant, superseded as execution config**) | Daemon-config lab profile schema: image digest ref, setup/test commands (daemon config only — load-time refusal for PR-head-sourced commands, R32), per-phase wall ceilings (E3: setup 600 s / test 1800 s / repro 1800 s, no global cap), effort default (R36), network phases; `lab_fork_policy` deny-by-default separate knob (R33); OCI image ref required at load — no in-process fallback (R41). **Superseded as the canonical execution config by GitHub Actions workflows while parked** (base-supplied workflow + digest-pinned stock container by default, bespoke `caduceus-lab` only under a Q3 publish-anyway tick; Caduceus consumes check runs, executes nothing itself); schema retained dormant until staged removal (Q6/RPL-9) — validates at load, drives nothing | daemon config + lab profile types; tests | M | Dormant acceptance met: PR-head command sourcing refused at load (pin); ceilings default-deny when unset. No dispatch consumer exists while parked |
| L3 — Two-phase dispatch (**branch-only dormant, superseded**) | Setup container (network: dependency fetch per profile) → test container (offline, no egress route) → optional repro@base (trusted profile test at base vs head, R37); no single-phase path exists in code (R34); setup failure short-circuits with an error row, never partial silent success. Built on `cursor/lab929-rebase-e1a1` (PR #945 draft), **not on main** at the park ruling. **Superseded as canonical dispatch by Actions base+head jobs** (§2 form); do not merge as the canonical path. Single end-state sequence (§3): park-comment on #945 at freeze → close #945 `not_planned` (superseded) **before** #929 closes → branch deleted after the removal PR merges | lab dispatch alongside executor; tests | M | Dormant acceptance (branch): test phase has no egress (pin); divergence attributable or `inconclusive`; setup failure error row in call order. No tick hook in any case |
| L4 — LabResult + H5b seam fill (**merged dormant, fill deferred**) | Versioned lab envelope: `exec_outcome`, `exec_exit_code`, `exec_duration_ms` per phase, stdout/stderr sha256 over scrubbed text + scrubbed byte lengths (raw lengths never persisted), `image_digest` (null only under in-process lab), named `phase_timings_ms` keys {prep, finder, verifier, synth} (never B3 evidence); fields + decode pins landed (#944); the fill from L3 dispatch is **not built** and deferred — under the Actions framing check-run evidence is consumed natively, so the fill is required only if a revival ruling re-adopts the envelope; envelope itself is a removal candidate under Q6/RPL-9; old lab rows decode (serde-default) until removal | lab envelope (soak rows); executor tail validation; tests | M | Dormant acceptance met: old rows decode; digests only, never raw output (pin); malformed envelope rejected at intake, never persisted; UA construction-site registry pin incl. checks client (H5b remainder) |
| L5 — Golden path (**parked, not built**) | Pinned private-client PHP golden path (named: `Barkway-app/app` — see Entry gate E4) end-to-end: profile → two-phase dispatch → LabResult → finding evidence; full suite v1, no subsetting (R39); public-registry deps only, no credentials (R40). Under the Actions framing its revival form is a workflow in the golden repository (base-supplied, §2) whose check runs Caduceus consumes | golden-path profile + dogfood record | M | **Not applicable while parked.** The golden path was the lab's sole consumer; with nothing acting on verdicts, no live run is owed. Revival reinstates this row (name already given) |
| L6 — Effort + repro hardening (**parked, not built**) | Effort per R36: per-profile config default; allowlisted rerun may raise to `high`, echoed in LabResult + capture; deterministic repro v1 environment-pinned (image + lockfile digests echoed where present); flaky repro labelled `inconclusive`, never forced. Under the Actions framing the daemon allowlist/echo machinery is unnecessary (effort, if ever wanted, rides workflow/check output) | lab config + dispatch; tests | S–M | **Not applicable while parked.** Design packet in the project store preserves the daemon-side shape should a revival ruling ever want it |

#### Track H-tail — Phase 4 retagged cohort

| Slice | Gate / acceptance |
|---|---|
| H-TVB — #925 B3 verdict run | Shipped aggregator on the PR1 segment (T0 `2026-12-21T13:58:39Z`) at settled N≥20 (cache ≥100 measurable + coverage ≥0.50; first-send ≥20 lane-runs); verdict exactly once on #861 with {5,10,15,25}% sweep; arm needs CI95 lower ≥10%, decline CI95 upper <10%. At the 17:56 Europe/London readout: 19/20 qualifying, E2 exact saving 0.0000 (all batches size-1) ⇒ trends decline. Same run emits #866/#867/#868 numbers + #854 tail. Completes before any segment-flipping deploy (D2) |
| H-TAP — #871 ordered taps | Landed via #937 (`a804fa9f`). Deps met (#853 echoes, #861 delay seam). Ordered `(lane, round, tool, path arg, duration ms)` taps, serial-wall reconstruction, leakage pin (predict at t uses only taps ≤t); labelled mechanics only, never production-gate evidence |
| H-H5a — #860 full H5a + H5b | Beyond minimal stamper: pin-vs-acquired split, regime tagging, loss-window matrix pins, dogfood proof per regime (stamped digest == independently computed digest), aggregator provenance consumption. D-rulings recorded on #860 (2026-12-21); full H5a landed via #938 (`7f863059`, schema v16 — see PR-H5a row erratum). Remaining: H5b addendum + per-regime dogfood proof on live captures (#860 stays open) |
| H-ARM — #862 ablation | Gated on #925 cohort: lab-only arm knob, order-digest equality serial-vs-batched, Tier-G before any win claim |
| H-C2C3 — #863 hunk fetch + pairing | Behind PR-H1 premise; deny-before-serve pins; if B3 declined and H1-ON never arms, batched-path premise needs re-ruling on verdict numbers before build |
| H-C1 — #864 search bundle | After #863; shared cumulative cap, withheld totals only; inconclusive arm ships default-off |
| H-HP — #865 prefetch shadow/runtime | Needs #871 + #862 + #863 and post-H1 batched baseline (tool-wall ≥15% labelled prior, shadow economics priced at contended wall); decline branch re-ruled on verdict numbers (below) |
| H-HV — #866 verifier clusters | #835 met (`86b075ed`); gate is verifier-tail ≥20% labelled prior + 429 readout from #925 run; blinding, cap-pool overshoot bound, abort semantics per Phase 4 row |
| H-HPREP — #867 prep overlap | Gate prep fetch share ≥1% of round wall (labelled prior) from #925 run; manifest/prime byte-equality pins |
| H-H2 — #868 cache decision | Record-only decision on #925 first-send split (ΔCI95 lower >0 AND Δ ≥10% of lane-0 median first-send `cache_read`); prompt-restructure arm shape lives here if triggered. **Recorded 2026-12-21: declined** (Δ = 0 tok, CI95 [−128, 0], threshold 179.2 tok on median 1792 tok; #925 comment 7923030609; issue record #868 comment 7924441193; reopen trigger in the H2 row) |
| H1-ON — switch-on (conditional) | Only on B3 arm: CAD-202 transplant fix + `tool_batching` flip + dogfood readout (0 digest mismatches, min-n 20). Decline branch ruled 2026-12-21: keep the merged batching core dormant (`02aea401`, default `false`), no revert; #863/#865 premise re-ruled on recorded numbers |

#### Track P — publish and proof

| Slice | Gate / acceptance |
|---|---|
| P-ANN — #857 annotations | Both images: manifest annotations (created/version/revision/source/title/description/base.name/base.digest/licenses), post-push assert on the published digest, OCI (buildx) manual-push docs. Ruled 2026-12-21: SBOM explicitly deferred (`sbom: false` + in-workflow record; SLSA provenance already attaches); `created` derived from `SOURCE_DATE_EPOCH`. Code lands pre-tag; first real assert + pin update at first annotated publish — TODO(JAKE): tag string. **Lab leg tick-dependent (park 2026-12-22):** stock digest-pinned runner/container images are the default Actions image source, so the bespoke leg runs at `v3.0.0` only if Q3 ticks publish-anyway (annotation assert + pin exactly as written); otherwise the leg defers to revival and the image assets become removal candidates (Q6/RPL-9). Worker-image scope unchanged |
| P-PUB — #705 canonical publish | Ruled 2026-12-21: proceed on shipped `caduceus-worker` name, no rename. First-ever `publish-worker` run is the next tag (unproven until assert passes); documented `sandbox.image` pin updated from the real digest in the same publish change; no placeholder remains on updated surfaces |
| P-DOG — #858 dogfood readback | Enablement approved 2026-12-21 (operational hold lifted). Acceptance: happy-path create→complete + one supersession, API readback (id, conclusion, head SHA) recorded on #858; sticky-first ordering unchanged |
| P-SOAK — #743 close-out | Approved 2026-12-21 as required evidence: ≥3 clean post-fix admissions, rollback rehearsal record, #703 conditions — recorded on #743; blocks E2 |
| P-PROBE — #851 human probes | PV-09/GAP-3/GAP-4 carried open as a dated named exception (ruled 2026-12-21); human/operator probes only (PV-09 needs a human fork PR); #851 remains their record, not completed |

### Decision register (R32–R40, ruled)

| ID | Ruling | Consequence |
|---|---|---|
| R32 Lab commands | Daemon config only v1; never PR-head (ratified); **parked 2026-12-22** | Execution config canonical form is the base-supplied GitHub Actions workflow + digest-pinned container image (§2); the daemon `lab:` schema's load-time refusal for PR-head-sourced commands stands dormant — validation only, nothing executes |
| R33 Fork lab | Separate deny-by-default `lab_fork_policy` (ruled 2026-12-21); **parked 2026-12-22** | Fork lab exposure independent of `allow_fork_prs`; L2/L3 admission checks the lab knob; no admission call site runs while parked |
| R34 Lab network | Two-phase only (ratified); **parked 2026-12-22** | No single-phase dispatch path in code; test phase offline by construction — structural rules stand for revival, dormant until then |
| R35 Lab cache | No cache mount v1; no shared cache (ratified); **parked 2026-12-22** | Setup fetches fresh per run under E3 ceilings; revisit needs poisoning analysis + recorded amendment |
| R36 Lab effort | Per-profile daemon-config default; allowlisted rerun may raise to `high` (ruled 2026-12-21); **parked 2026-12-22** | Allowlist was to live in daemon config only, echo in LabResult + capture (L6 pins) — machinery not built and not pursued while parked; under the Actions framing any future effort echo rides workflow/check output, not daemon machinery |
| R37 Repro | Deterministic v1: trusted profile test at base vs head (ratified); **parked 2026-12-22 — Actions form pending Jake tick (Q2)** | Daemon route dormant with L3. If ticked (§2): base-supplied Actions workflow runs the trusted test at head and merge-base SHAs in two jobs under the same pinned image; Caduceus consumes check-run evidence and executes nothing itself; divergence attributable by job digests or labelled `inconclusive` |
| R38 Lab image | `caduceus-lab`, amd64-only v1, digest-pinned, pull-policy reuse (ruled 2026-12-21); **parked 2026-12-22** | Test-execution image distinct from review worker image; multi-arch deferred; image merged dormant; publish at `v3.0.0` tick-dependent (Q3: stock digest-pinned images are the default Actions source, bespoke publish-anyway is an optional tick) |
| R39 Lab suite | Full suite v1; separate lab resources (ratified); **parked 2026-12-22** | Lab ceilings are profile fields, never drawn from review-engine budgets — dormant; Actions jobs share hosted-runner resources, so the separate-resources clause applies only if daemon execution is ever revived |
| R40 Private deps | Unsupported v1 (ratified); **parked 2026-12-22** | Golden path uses public-registry deps only; needing private deps is out of v1 scope by name, never a silent failure — dormant; Actions route: fork jobs receive no secrets by platform default and executing jobs must not be granted credentials by workflow design (§2) |

R41 stands touched only as noted in L2 (OCI required iff lab
enabled; deletion remains Phase 6). Parked 2026-12-22 with
Track L: the OCI-required-iff-lab-enabled clause is dormant
(config validation only) until revival.

### Sequencing and dependencies

1. Decisions record first, on their owning issues. Jake-ruled
   items above are recorded; #860 D-rulings recorded 2026-12-21
   (full H5a landed #938); gate-slot ordering remains owed
   (Revisits) and blocks its builders only.
2. #925 verdict run (light pre-booked slot) before any deploy that
   flips the primary measurement segment; one run produces B3 +
   #854 tail + #866/#867/#868 numbers.
3. Due-now builds in gate order: #871 taps (landed #937); #860
   full H5a (landed #938; dogfood proof remains). Conditional
   cohort (#862–#868, H1-ON) only on its
   recorded numbers — no cohort PR opens on issue-body deps alone.
4. Track L **parked 2026-12-22**: L1/L2/L4 merged dormant, L3
   branch-only dormant, L5/L6 not built. Revival (recorded Jake
   ruling) re-arms the entry gate in order — E4 name, then the
   E7 lab leg at a tag — before any new Track L build opens;
   lab field names remain L4's (H5b row) — #860 must not
   pre-spend them outside L4.
   Execution config on any revival is GitHub Actions-first (§2);
   the daemon dispatcher is not re-armed unless separately ruled.
5. Publish track at the release tag: #857 assert + #705 publish +
   pin update are one moment; workflow/docs code merges ahead of
   it. #858 readback and #743 evidence are operator records, not
   build slices.

### Rollback

- No lab profile ⇒ no lab runs. Rollback of any lab slice =
  remove/disable its profile in daemon config; image rollback =
  revert to the prior digest pin (digest-only form).
- LabResult/capture additive fields decode under serde-default;
  the rollback capture-loss window is the Phase 4 runbook window
  (retain unreadable, report, never silent).
- Batching decline branch: core retained dormant, default
  `false` (ruled 2026-12-21) — nothing to roll back.

### Acceptance (phase)

Phase 5 closes when: (i) the golden path runs live under a lab
profile returning a validated LabResult (per-phase `exec_*`,
scrubbed digests/lengths, `image_digest`, named `phase_timings_ms`)
with evidence on #780 — **not required while Track L is parked
(2026-12-22)**: the park ruling replaces (i) with the dormant
acceptance in the Track L table, and revival reinstates (i)
verbatim; check-run attribution evidence (§2) does not satisfy
(i), which was written for the golden path specifically;
(ii) containment pins green (no credential/
state in lab containers, envelope-only return, raw output never
persisted) — standing invariants restated for the Actions
framing: no lab containers run while parked; on the Actions
route the only evidence return path is check-run evidence
consumed natively for display/record (informational only,
never a gate input, §2 integrity label), and the LabResult
envelope-only return is retired with the dispatcher;
(iii) every lab run executed under recorded E3
ceilings, over-ceiling fixture proving the kill/error-row path —
vacuous while parked (no daemon lab run executes); on the
Actions route execution bounds are the workflow's
`timeout-minutes` and job limits (workflow-owned, not E3
ceilings), and the L3 over-ceiling kill fixture is retired
with the branch. Neither (ii)'s nor (iii)'s restatement is a
phase-exit requirement until a revival ruling reinstates
daemon execution;
(iv) inherited tails dispositioned — B3 verdict once (#925), each
of #862–#868 arm/decline/`unmeasurable` on its numbers, full H5a
dogfood proof per regime (#860), #858 readback, #857 assert + pin
(#705), #743 closed or carried exception with dated ruling, #851
carried exception standing; (v) this section truthful at close
(profile schema, LabResult fields, fork policy, effort default,
image name) with revisits dispositioned below. No all-decline
close without explicit close-gate acceptance (Phase 4 rule
carried forward); no claim exceeds its lab/verdict evidence.

### Revisits and open values

- **Slow-lane pin; C4/C5/C6 locked-plan non-goals** — declined
  for Phase 4, revisit at Phase 5 gate. Disposition still owed;
  none is on the lab critical path. Recommendation carried in
  elaboration: carry declined unless an owner names gate numbers
  (slow-lane only on H0-TAP evidence of such a shape).
- **#860 D-rulings** — schema bump, `image_digest` semantics,
  pin-field form, regime tagging, aggregator-consumption scope,
  plus template-hash/partial-capture ratifications: recorded on
  #860 (2026-12-21) before coding; full H5a landed via #938
  (`7f863059`). Still owed: H5b addendum + per-regime dogfood
  proof (#860 remains open for those).
- **TODO(JAKE) values** — spend ceilings (E3) filled: setup 600 s /
  test 1800 s / repro 1800 s, no global cap, recorded on #928
  (comment 7924499782, 2026-12-21 Europe/London). Still owed:
  golden-path client repo name (E4) and release tag string
  (E7/P-ANN). No slice invents these; each remaining TODO clears
  by an issue-recorded value.
- **Seed-`file_diff`/cross-generation memo** — parked; trigger
  unchanged (H0 duplication measurement, #748 link); cut the
  follow-up only if triggered.
- **apt pins + `git --version` assert** — owed to the deploy
  runbook image section; L1 inherits the same assert discipline.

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

Wiki retirement (Jake ruling 2026-12-21): the `caduceus.wiki` is
retired and deleted in this final phase, last. First migrate all
load-bearing wiki content into repo docs (notably State-Recovery,
linked from `AGENTS.md`), regenerate and clean up the in-repo
docs/prose accordingly, sweep every in-repo reference to the wiki —
and only then delete the wiki repo.

---

## Operating notes

- Rolling wave: ≤8 open child issues; one live phase epic.
- Draft PRs until local gate green; then barkley-assistant review loop.
- Local builds only; one cargo-family invocation at a time;
  `TMPDIR=$HOME/.cache/build-tmp`, `--target-dir <repo>/target -j 6`.
