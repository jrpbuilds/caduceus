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

## Phase 1 — Engine vertical (outline)

Status: Stub. Goal: one PR reviewed end-to-end by in-daemon engine,
published as sticky; auth still PAT via 0.2 seam; default `engine: oci`.

Steps (file at Phase 0 gate): 1.1 PrepBundle + mirror helpers · 1.2
`ChatClient` · 1.3 RepoTools · 1.4 single-finder slice · 1.5 tool loop
(split L) · 1.6 dedupe · 1.7 sticky table rewrite.

Spikes during Phase 1: **S1** gateway structured-output+tools · **S2**
thinking-blocks tool loop.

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
