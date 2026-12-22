# Lab tests: ordered call taps, soak aggregation, and Track L

This document describes the lab tests in this repository: what exists
today, how they are performed locally, and how lab execution was designed to be performed under Track L
(parked 2026-12-22 — no lab execution runs; see `caduceus-3.md`
Phase 5). It is the operator reference for the
H0-TAP ordered lab call taps (#871), the L2 soak runner and aggregator,
and the Track L lab-image and lab-profile slices (#927/#928).

Status at a glance (2026-12-22, Europe/London):

| Surface | State |
|---|---|
| Ordered lab call taps (#871) | Landed on `main` via #937 (`a804fa9f`; gen-1 fix `32e6476c`) |
| L2 soak runner + aggregator | On `main`; runner is env-gated and spends nothing by default |
| Track L image (L1, #927) | Merged via #942, unpublished — parked 2026-12-22, publish deferred (§4.1) |
| Track L profiles (L2, #928) | Merged-inert via #943 — config schema only; parked, no live profile runs (§4.2) |
| Lab dispatch/execution (L3+) | **Not shipped** — dispatch branch-only (PR #945, frozen); parked, nothing executes (§4) |

Nothing in this document changes that: tap rows and soak rows are lab
mechanics evidence only and never feed a production gate. Production
gate evidence still comes from the capture timing echoes (§2.3).

## 1. Vocabulary

- **Lab tap** — one ordered row per executed tool call in a lab finder
  run: `(lane, round, tool, path argument, duration)`.
- **Echo** — the timing aggregates the production loop already stamps
  into `FinderLoopStats` and persists on the capture record
  (`tool_exec_ms`, `batch_saving_ms`, `tool_rounds`). Taps reconcile
  against the echoes; they do not replace them.
- **Soak** — full-engine live lab runs over the frozen SYN-L2
  composite corpus, scored against seeded-defect gold, aggregated
  offline. Soak spend is opt-in per run (§3.4).
- **Track L** — the Phase 5 verification lab proper (#780): L1 lab
  image (#927), L2 daemon lab profiles (#928), then dispatch and
  golden-path slices. The L0 elaboration landed as #935
  (`origin/main` @ `d5216b23`); the build slices below remain gated. Parked 2026-12-22 (merged-dormant substrate; see `caduceus-3.md` Phase 5).

## 2. What exists today

### 2.1 Ordered lab call taps (#871, H0-TAP)

The seam lives in `src/review/engine/loop.rs` (landed via #937
@ `a804fa9f`):

| Item | Shape |
|---|---|
| `LabCallTap` | `{ lane: String, round: u32, tool: String, path_arg: Option<String>, duration_ms: u64 }` |
| `LabTapSink` | `Arc<Mutex<Vec<LabCallTap>>>` — append-only, shared across lanes |
| `new_lab_tap_sink()` | Fresh empty sink for one lab run |
| `lab_path_arg(tool, args)` | Principal argument: `path` for `read_file`/`file_diff`, `pattern` for `search`, `prefix` for `list_files`; `None` when absent or non-string |
| `record_lab_tap(...)` | Poison-tolerant push: a poisoned sink recovers the vec and keeps recording; observation must never fail a lane |
| `run_finder_loop_with_taps(..., lab_taps: Option<&LabTapSink>)` | Tap-recording loop entry point (lab harnesses). `run_finder_loop_with` keeps its pre-tap signature as a `None`-sink wrapper — production (`src/review/engine/mod.rs`) calls the wrapper, so no production caller threads a lab argument |

`round` is the loop's 0-based round index, matching the aggregator
`LabTapRow` grouping convention (§2.5). There are two record sites,
both at the executed call's serve point:

- **Serial:** at the timed executor await, in call order by
  construction.
- **Batched:** in the reply-order serve loop, so rows land in call
  order even when batched completions reorder.

#### Executed-only semantics

Only executed calls produce a row:

- single-flight duplicates share their leader's execution (and row);
- inline malformed/unknown errors produce no row;
- stubbed calls produce no row.

This mirrors the H0-ECHO timing aggregates' executed-only set exactly,
which is what makes the exact reconciliation in §2.3 possible. Taps
never enter `FinderLoopStats` or the capture record, and production
always passes `None` — the `None` path is two early returns in
`record_lab_tap`.

### 2.2 The six #871 pins (`tests/eval/lab_taps_test.rs`)

The harness is self-contained in the test file: a slim git fixture
(bare mirror + production prep/tool schemas) behind a scripted
`FakeClient`, with a `DelayedExecutor` implementing the `ToolExecutor`
delay seam from #861 — scripted per-call delays and `Notify` gates,
plus a completion-order log the fixtures assert against. A `run_lane`
helper drives `run_finder_loop_with` with an optional sink; tap
consumers in the harness are `serial_wall_ms` (Σ durations),
`batch_sizes` per `(lane, round)`, `batch_distribution`,
`reconstructed_batch_saving_ms` (Σ over rounds of `Σ − max`), and the
prefix-only predictor `predict_seen_paths(prefix)`.

| Pin | What it proves |
|---|---|
| `lab_taps_record_every_execution_in_call_order_serial` | Every execution records a row, in call order: 5 calls across 2 rounds (3 + 2), all fields exact, including per-tool principal-argument extraction (`path`/`pattern`/`prefix`). Also pins serial-wall reconstruction against an untapped control run of the same script (band pin over the 200 ms scripted-delay sum). |
| `lab_taps_batch_distribution_labelled_and_reconstructs_serial_wall` | Rounds of 3 + 2 under batching: tap Σ and per-round `Σ − max` reconstruct the echoed aggregates exactly (batched wall beats the serial sum), and `batch_distribution()` carries the exact mechanics label `lab mechanics only: tap rows measure lab executions, never production gate evidence`. |
| `lab_taps_leakage_prefix_only_prediction` | Leakage pin: with a round-1 fixture read of `future.txt`, each prefix prediction (`t < future_idx`) equals an independent fold over `taps[..=t]` computed in the test (never the helper against itself) and never contains `future.txt`; the full-stream prediction does contain it, proving the fixture bites. A predictor at time *t* uses only taps ≤ *t*. |
| `lab_taps_call_order_not_completion_order_batched` | Spec H0-TAP pin: the gated executor releases completions `c → b → a`, the fixture asserts that reversed completion order really happened, and the taps still read `[a, b, c]` — tap order is call order, not completion order. |
| `lab_taps_multi_lane_shared_sink_preserves_per_lane_order` | One shared `Arc<Mutex<Vec<_>>>` sink across concurrent lanes: per-lane order is preserved in the shared vector and each lane's Σ reconciles exactly with its own echo. Cross-lane interleave in the sink is execution interleave, by design. |
| `lab_taps_duplicate_and_inline_error_emit_no_row` | Executed-only set under batching: a single-flight duplicate and a malformed-arguments inline error emit no tap row; taps are exactly the two leaders and still reconcile Σ/saving with the echoes. (The loop's `executed_calls` counter counts leaders + inline resolutions — 3 here — while tap rows exist only for exec-ms-bearing leaders; the pin asserts both sides.) |

Two traps worth recording:

- **Registration trap.** Every test binary in this crate is declared
  explicitly in `Cargo.toml`. The #871 branch adds
  `[[test]] lab_taps_test` beside `lab_soak_test`; without it the new
  file silently does not build and a full gate can report a false
  green (in the #871 build this surfaced as a no-match filterset error
  on the focused run — see §6).
- **Harness-only consumption.** Taps are not yet wired into the
  `lab_soak_test` row format or the H0 aggregator input (§2.5).
  Converting harness rows to aggregator rows is a trivial field
  projection and is follow-on work when those consumers land.

### 2.3 Capture/echo reconciliation (what the taps reconcile against)

The production loop times executed tool calls into `FinderLoopStats`
(H0-ECHO, #853), and capture assembly
(`src/review/engine/capture.rs`, `CaptureLaneLoopStats::from_tap`)
persists the per-lane timing echoes on the capture record:

| Echo field | Meaning | Presence rule |
|---|---|---|
| `tool_exec_ms` | Σ of timed executor wall (ms); malformed/stubbed calls excluded | `Some(0)` = nothing timed on a launched lane; `None` = pre-existing/not echoed, never read as 0 |
| `model_send_ms` | Σ of `complete()` wall incl. in-client retries/backoff | Same as `tool_exec_ms` |
| `batch_saving_ms` | Per tool-bearing round, Σ durations − max (a one-call round saves 0) | `Some(0)` = echoed zero saving; `None` = not echoed |
| `tool_rounds` | Rounds executing ≥1 tool call | `0` = none (single-shot lanes) |

Because taps and echoes consume the **same measured durations** over
the **same executed-only set**, reconciliation is exact equality, not
a statistical band:

- Σ of tap `duration_ms` per lane == echoed `tool_exec_ms`;
- Σ over `(lane, round)` groups of (`Σ − max`) == echoed
  `batch_saving_ms`;
- tap row count and grouping == echoed `tool_rounds` discipline.

The one band pin is the untapped-control comparison in the serial pin
above (scripted delays vs measured wall). Everything else is
`assert_eq!` on integers. If a future change breaks executed-only
parity between the tap sites and the echo sites, these equalities fail
loudly — that is the point of the pin.

### 2.4 `engine_loop_test` harness usage

`tests/review/engine_loop_test.rs` is the existing loop harness the
tap seam threads through: scripted `FakeClient` tool replies, a fake
`ToolExecutor`, optional `BatchContext` for the batched dispatch, and
an in-test order digest pinning serial-vs-batched served-order
equivalence. Its `run_finder_loop_with` call sites use the
production wrapper (no tap sink) — the harness proves loop
behaviour without taps, and the lab harness (§2.2) proves tap
behaviour through `run_finder_loop_with_taps` over the identical
loop body. Branches built against the brief trailing-parameter
shape (`cursor/labtaps871-bf3b` @ `d114aba1`) need the rename on
rebase (see §7).

### 2.5 L2 soak runner, aggregators, and the aggregator tap shape

**Runner — `tests/eval/lab_soak_test.rs`** (B3, PR #762). Full-engine
live runs (`run_engine` over production assemblies and a fixture repo)
over the frozen SYN-L2 composite corpus (`l2-composite` stratum),
scored against seeded-defect gold. Paired arms on the same cases:
A control (path order, nudge off), B order-only (production priority
order), C order + nudge (coverage-nudge prototype on). Ignored by
default; nothing in this lane spends unless explicitly armed (§3.4).
Each run appends one JSONL row (schema `l2-lab-soak-run/1`) with
case/zone/shape/arm/repeat, models, budgets, capture facts, token
spend, per-defect outcomes, per-lane round/examined counts, and the
runner-side nudge-firing observation. The runner does not aggregate
into a ruling.

**Aggregator — `tests/unit/soak_l2_aggregates.py`** (B4, dispatch
#769; tests in `tests/unit/soak_l2_aggregates_test.py`). Pure,
offline, read-only over `l2-lab-soak-run/1` rows. It prints the
measurement tables as markdown: per-arm defect found/missed with
Wilson CIs (pooled and per-case, by tercile/kind/zone), paired arm
deltas, reconstructed nudge compliance (a labelled proxy — exact
post-fire gains are unmeasurable from final counts), and spend sums.
Optional capture join (`--capture-dir DIR`): rows join captured
`run-*.json` by `run_id` when present, else by exact lane-signature
only when unique; ambiguous rows stay unjoined and are counted.
Joined captures supply disjoint usage legs for billed-equivalent sums;
without a join, spend is prompt/completion tokens only and labelled
as such. Defaults: `$CADUCEUS_LAB_SOAK_OUT` or `./lab-soak-runs.jsonl`.

**Aggregator tap shape — `tests/unit/h0_aggregator.rs`.** The H0
aggregator consumes a narrower tap row, `LabTapRow { lane, round,
duration_ms, binary_sha256 }`, and prints lab mechanics (duration
shape normalised to unit mean; batch-size histogram from
`(lane, round)` groupings). Lab numbers are structurally barred from
gate verdicts there. The #871 harness `LabCallTap` carries strictly
more (tool, path argument), so feeding this shape later is a field
projection dropping `tool`/`path_arg` and adding the binary digest —
not yet wired (§2.2).

## 3. How the lab tests are performed locally

These rules combine `AGENTS.md` with the recorded #871 build-lane
practice. The sandbox `/tmp` is a quota-capped RAM disk and may carry
a `CARGO_TARGET_DIR` override that beats `.cargo/config.toml` — never
build or test on `/tmp`.

### 3.1 Lane isolation rules

- **Worktree per lane.** Each lane works in its own worktree
  (e.g. `~/Projects/jrpbuilds/caduceus-wt-labtaps871`); never switch
  branches or build in the shared checkout
  (`~/Projects/jrpbuilds/caduceus`, which may sit behind `origin/main`).
- **Target dir per lane.** Pass `--target-dir` on every cargo
  invocation: the shared `<repo>/target` in the Felix lane, or a
  dedicated lane dir such as
  `~/Projects/jrpbuilds/caduceus-targets/<lane>` in prep lanes.
- **One cargo family at a time.** Do not start a second cargo while
  one is running. Felix's lane uses `-j 6`; prep lanes use `-j 2` with
  a `pgrep` yield guard before **every** cargo-family invocation:
  poll for `cargo`/`cargo-nextest` processes, wait while another lane
  holds the machine, and log the PID yielded to. The guard cannot
  stop a co-tenant starting mid-run — long full runs under co-tenancy
  are expected to be slower, and timing-sensitive tests must be read
  accordingly (§3.3).
- **TMPDIR.** Before cargo or pytest:
  `mkdir -p $HOME/.cache/build-tmp` and
  `export TMPDIR=$HOME/.cache/build-tmp`.
- **Format.** Apply with plain `cargo fmt`, verify with
  `cargo fmt --check` (the recorded #871 gate form: one plain apply
  was needed when the newly registered test target first entered
  fmt's scope). All other cargo calls carry `--locked`, `--target-dir`,
  and `-j` per above.

### 3.2 Gate commands

```bash
mkdir -p $HOME/.cache/build-tmp
export TMPDIR=$HOME/.cache/build-tmp

# Format (plain apply, then verify)
cargo fmt
cargo fmt --check

# Lint — Felix lane: -j 6 with --target-dir <repo>/target.
# Prep lane: -j 2 with a dedicated lane --target-dir, pgrep-guarded.
cargo clippy --locked --all-targets \
  --target-dir <target-dir> -j 6 -- -D warnings

# Focused lab pins first (fail fast on the slice, not the suite)
cargo nextest run --locked --all-targets \
  --target-dir <target-dir> -j 6 -E 'binary(lab_taps_test)'
cargo nextest run --locked --all-targets \
  --target-dir <target-dir> -j 6 -E 'binary(engine_loop_test)'

# Full suite, clean-env control (see §3.3), no fail-fast census
env -u GIT_CONFIG_GLOBAL cargo nextest run --locked --all-targets \
  --target-dir <target-dir> -j 6 --no-fail-fast

# Python gate
uv run pytest -q tests/plugin/ tests/integration/bridge_test.py
```

Run focused binaries before the full suite: a filterset that matches
no binary is an error to investigate (unregistered `[[test]]`, §2.2),
never evidence of green. `uv sync` once after cloning installs the
locked Python dependencies (Python 3.12 via committed `uv.lock`).

### 3.3 Reading pass/fail: two known environment artefacts

**`GIT_CONFIG_GLOBAL` leak (always report as-is + control).** The
agent sandbox exports `GIT_CONFIG_GLOBAL` pointing at the worker
gitconfig whose `include.path` chain production git subprocesses
inherit. Symptom: `finalize_commit_test::config_name_and_host_email_merge`
fails as-is — left `("Ops Bot", "caduceus@daemon.local")`, right
`("Ops Bot", "host@example.com")` (`tests/finalize/commit_test.rs:99`)
— because leaked global config overrides host email discovery.
Control: the same run under `env -u GIT_CONFIG_GLOBAL` passes 7/7.
Conclusion when the pair splits this way: sandbox-leak artefact,
unrelated to the change under test. (The lab harnesses themselves
defensively `env_remove` `GIT_CONFIG_GLOBAL`/`GIT_CONFIG_SYSTEM`/
`GIT_CONFIG_COUNT`/`KEY_*`/`VALUE_*` in their git fixture helpers.)
Rule: never report an as-is failure without its clean-env control,
and never report the control without disclosing the as-is result.

**Known pre-existing timing failure.** `lanes_test::panicking_lane_isolates_without_payload_leak`
(`tests/review/lanes_test.rs:1429`) asserts a panicking-lane
`run_engine` completes in < 5 s. On the #871 head under `-j 2`
co-tenancy it measured 5.519–5.539 s; the base control (pristine
`ae70fd2c`, solo, detached probe worktree) failed identically at
11.853 s under a load spike (load avg 46.60 on 4 cores). Identical
failure on base ⇒ pre-existing environment timing fragility on this
box, not the change under test (on the production `None`-sink path
#871 adds two early-return calls). Disposition: check load, re-run
solo, and compare against a base control before attributing the
failure; do not fix it inside an unrelated slice.

Recorded #871 gate census on the final tree (for calibration, not a
standing expectation): `lab_taps_test` 16/16 (5 pins + 11
shared-fixture tests), `engine_loop_test` 128/128, clippy rc 0,
pytest 310 passed, clean-env full nextest 5621 passed / 1 failed
(the lanes timing case above) / 40 skipped over 5622 run. An as-is
fail-fast full run stops at the first failure (1740 passed before the
leak case stopped it at 1741/5622) — use `--no-fail-fast` clean-env
when you need the census.

Safety reminders that bind every lane: never edit daemon state, claim
files, or transcripts directly; never start a second cargo-family
invocation beside a running one; free a full `/tmp` by removing
`/tmp/cursor-sandbox-cache`, never by deleting `<repo>/target`.

### 3.4 Performing a live soak run (spending, opt-in)

The soak runner is ignored by default and spends nothing. A live run
requires Jake's per-gate GO and the live env, exactly as documented
in the runner header:

```bash
CADUCEUS_LAB_SOAK_LIVE=1 CADUCEUS_LLM_BASE_URL=<v1 url> \
CADUCEUS_LLM_API_KEY=<key> \
cargo test --test lab_soak_test --target-dir <target-dir> -- \
  --ignored --exact lab_soak_live --nocapture
```

Optional env: `CADUCEUS_LAB_SOAK_CASES` (csv of case ids, zone letters
A/B, or `all`), `CADUCEUS_LAB_SOAK_ARMS` (csv subset of `a,b,c`),
`CADUCEUS_LAB_SOAK_REPEATS`, `CADUCEUS_LAB_SOAK_MODEL` /
`_VERIFIER_MODEL`, `CADUCEUS_LAB_SOAK_OUT` (appended JSONL row path,
default `lab-soak-runs.jsonl`). Aggregate afterwards, offline:

```bash
uv run pytest -q tests/unit/soak_l2_aggregates_test.py   # aggregator pins
python3 tests/unit/soak_l2_aggregates.py lab-soak-runs.jsonl [--capture-dir DIR]
```

## 4. Track L: how lab execution will be performed (gated, not yet live)

> **Status: gated / not-yet-live.** Everything in this section is the
> ruled design from the Phase 5 elaboration (spec
> `docs/architecture/caduceus-3.md`, Track L) and the L1/L2 build
> packets. No `LabResult`, `lab_fork_policy`, `caduceus-lab` image, or lab
> dispatch code exists on `main` today. Do not perform these steps as
> live procedures until the gating rows below clear.

| Slice | Issue | State |
|---|---|---|
| L0 elaboration | #935 | Landed (`origin/main` @ `d5216b23`) |
| L1 lab image | #927 | Built on branch `cursor/labphp927-bf3b` (docker build + smoke PASS, throwaway-registry digest-pull PASS); Rust gate + PR slot owed; **publish gated** on the release tag (J1) |
| L2 lab profiles + fork policy | #928 | Ready to build (config-only); **execution gated** on spend values (E3) |
| L3 dispatch, L4 capture, L5 golden path, L6 effort/repro | #929–#932 | Not built |

Common gates for both build slices: a Felix gate slot (one
cargo-family invocation at a time on the build host; full §3.2 gate
per slice), tests in `tests/` as `<subject>_test.rs`, and the L0
spec as the PR base reference. The packets recommend reading the
entry gate so spend-free slices (L1 image build, L2 config schema)
may open before E2 (soak ≥3 + rollback rehearsal) clears, while
execution slices (#929+) may not — confirm the waiver reading before
opening either PR.

### 4.1 L1 (#927): `caduceus-lab` image contract tests

**Artefact.** A new amd64-only test-execution image (`caduceus-lab`)
on branch `cursor/labphp927-bf3b`:
PHP runtime + Composer + git + CA roots on a digest-pinned base, in
`plugin-assets/lab-image/` (`Containerfile` + `README.md`),
distinct from `caduceus-worker` (review engine) and
`caduceus-worker-reference` (busybox fixture). Non-root `USER`, no
worker `ENTRYPOINT`, `ENV HOME=/tmp TMPDIR=/tmp` parity with the
worker image, no credentials or state baked in (R40: public-registry
fetches only, private dependencies unsupported), no SBOM
(`sbom: false`), no multi-arch (R38), no `src/` changes — pull-policy
reuse goes through the existing `ensure_image_with_adapter` /
`verify_digest` machinery in `src/executor/oci_image.rs`.
The base digest is obtained live at build time
(`imagetools inspect`, pinned `FROM …@sha256:<64hex>` with a
verification-date comment) — never copied from docs. GHCR repo name
recommended `ghcr.io/jrpbuilds/caduceus-lab` (J5, to confirm);
PHP version/extension set and Composer install method are Felix
rulings (F3); user/entrypoint contract is F4.

**How it will be tested.**

1. **CI job `oci-lab-image`** (cloned from `oci-worker-image` in
   `.github/workflows/ci.yml`, added to the `gate` job): local build
   only — never pushed, no registry credentials in PR CI — asserting
   non-root `USER`, entrypoint/CMD contract, in-container
   `php -v` / `composer --version` / `git --version`, `id -u != 0`,
   and amd64 architecture.
2. **Contract test `tests/executor/lab_image_contract_test.rs`**
   (planned; runs under nextest everywhere, no docker needed):
   parses the Containerfile and release workflow and asserts the
   digest-pinned `FROM`, LABEL title/description/source, non-root
   `USER`, php/composer/git install lines, **no** `COPY` of
   credentials/`.env`/config/state paths, and on the publish job:
   `platforms: linux/amd64` only, `provenance: mode=max`,
   `sbom: false`, a digest-only pin echo (`@sha256:` form, never
   `:tag@`), annotations iff L1 owns them (F2 vs #857).
3. **Clean-store pull (post-tag only).** Reuses the generic live path
   — `CADUCEUS_OCI_LIVE=docker|podman
   CADUCEUS_LIVE_TEST_IMAGE=ghcr.io/jrpbuilds/caduceus-lab@sha256:<64hex>`
   against `tests/oci_image_live_test.rs` (`ensure_image` +
   `verify_digest`, empty local store). This cannot pass before the
   first publish; record the run on #927 at the tag moment. Tag-only
   refs fail `verify_digest` — pins must be digest-only.
4. **Publish path** (`publish-lab` job in
   `release-worker-image.yml`, cloned machinery): `v*` tags on the
   canonical repo only, digest echo + digest-only pin echo +
   idempotent release-notes append. The README documents plain
   `docker push` as non-canonical (Docker-format) — the release
   workflow is the only canonical publish.

### 4.2 L2 (#928): profile and fork-policy config tests

**Schema (recommended freeze; placement ruling F5).** A top-level
daemon-config `lab:` section (sibling of `sandbox:`/`auto_review:`),
resolved to `Option<LabConfig>` on `Config`, with types in a new
`src/infra/config/lab.rs` (all `#[serde(deny_unknown_fields)]`):

```yaml
lab:
  fork_policy:                 # the lab_fork_policy knob (R33)
    allow_fork_prs: ["owner/repo"]   # BASE (watched) slugs; empty/absent = deny
  profiles:
    owner/repo:                # key = watched repo slug
      image: "ghcr.io/jrpbuilds/caduceus-lab@sha256:<64hex>"  # digest-only (R41)
      pull_policy: if_missing  # optional; default if_missing
      setup_commands:          # literal argv arrays only (R32); may be empty
        - ["composer", "install", "--no-interaction"]
      test_command: ["vendor/bin/phpunit"]   # required, non-empty argv
      network:
        setup: unrestricted    # the only phase allowed egress (R34)
        test: none             # anything else is a load refusal
      ceilings:                # required per phase; absent/0 = load refusal
        setup_wall_seconds: 600
        test_wall_seconds: 1800
        repro_wall_seconds: 1800
      resources:               # separate lab resources (R39)
        cpus: 2.0
        memory_mb: 2048
        pids: 256
        tmpfs_mb: 256
        shm_mb: 64
      effort: medium           # closed set: none|low|medium|high (R36)
```

**Spend ceilings.** Per-profile wall ceilings are ruled at
**setup 600 s / test 1800 s / repro 1800 s** for the lab programme
(§4.3). Status note, kept visible on purpose: these values fill
entry gate E3 (recorded on #928, comment 7924499782, 2026-12-21
Europe/London) under a require-at-load design — ceilings absent
or `0` refuse load naming the profile and phase, and no production
defaults are invented in code beyond these. They remain configured
values to write into a profile, not shipped code defaults, until
L2 lands; no live profile may run until the L1 image and L3
dispatch also exist.

**Fork policy (deny-by-default `lab_fork_policy`, R33/E5 — met).**
`lab.fork_policy.allow_fork_prs` names watched **base** repos and is
an independent knob: enabling review of a fork via
`auto_review.fork_policy.allow_fork_prs` must **not** enable lab.
Absent block ≡ empty list ≡ deny. The composed pure predicate L3
will call is `lab_eligible(repo, ForkStatus)` = profile present ∧
fork-allowed, fail-closed: same-repo allowed with a profile; fork
allowed iff the base slug is in the lab policy; head/base-repo-missing
denied. Head-repo identity is attacker-controlled and never consulted.
Admission is not review admission: `review_discovery` stays untouched
in this slice.

**Command sourcing (R32).** Commands exist only as literal argv
arrays in daemon YAML. There is no field that can name a repo file,
script path, or PR-head source, and `deny_unknown_fields` refuses any
attempted key (`test_command_file:` etc.) at load. The trust boundary
is who wrote the string (the daemon operator, per repo). Loading a
profile reads no files and no worktree.

**How it will be tested** (`tests/config/lab_profile_test.rs`,
planned; YAML-through-`Config::load_from` matrix in the style of
`tests/config/fork_policy_test.rs`):

1. Absent `lab:` ⇒ `cfg.lab() == None`; `Config::test_defaults`
   carries `lab: None`; pre-L2-shaped configs load unchanged.
2. A valid watched-repo profile resolves every field, including the
   `pull_policy` default `if_missing` when omitted.
3. Load refusals, each naming the field/profile: unwatched or
   malformed profile key; missing, tag-only, short, or non-sha256
   image; empty `test_command`; empty argv element; unknown profile
   key (`test_command_file:` — the R32 sourcing pin) or unknown
   top-level lab key; `network.test: unrestricted`; **each ceiling
   absent or 0** (all three phases); unknown effort value, and absent
   effort if J4 rules it required.
4. Fork matrix on the composed predicate, including the headline
   R33 independence pin: fork + review `allow_fork_prs` on the base +
   no lab policy ⇒ **denied**; fork + lab policy on a different slug
   ⇒ denied; missing head/base ⇒ denied even with lab policy present.
5. Lab fork-policy load validation: malformed or unwatched slug ⇒
   named errors.
6. Profile-less watched repo ⇒ `profile_for == None` and
   `lab_eligible == false` (no-dispatch pin).
7. Resource independence: differing `sandbox.resources` resolve
   identical lab resources (R39).
8. Regression sweep: `fork_policy_test`, sandbox-resolve and
   executor-config suites, `fork_routing_test` (review fork behaviour
   byte-unchanged), and the docs-contract canonical-keys pin.

### 4.3 How a lab execution will be performed (once L1–L3 land)

1. **Gate.** Resolve the profile by watched repo slug; require
   `lab_eligible(base, ForkStatus)` — profile present ∧
   `lab_fork_policy` admits the base (deny-by-default). No profile or
   no admit ⇒ no dispatch, no container, no spend.
2. **Acquire.** Pull the profile's digest-only image ref through the
   existing OCI machinery (`pull_policy`, default `if_missing`;
   `verify_digest` on the pin). Tag-only refs never reach this step.
3. **Setup phase.** Run `setup_commands` (daemon-config argv only)
   with network `unrestricted` — the only egress door (R34) — under
   the profile's `setup_wall_seconds` ceiling and `resources` block.
4. **Test phase.** Run `test_command` with network `none` under
   `test_wall_seconds` and the same separate resources.
5. **Repro phase (when invoked, L6).** Under `repro_wall_seconds`;
   effort defaults come from the profile's `effort` field, with any
   allowlisted raise-to-`high` action owned by L6 (#932), not L2.
6. **Record.** Outcomes land in the lab capture/result surface owned
   by L4 (not built yet). Until then, use the soak path (§3.4) for
   live lab evidence and the taps (§2.1) for loop-mechanics evidence.

Sequence note: L1 before L2 for the gate slot, but they are not
hard-dependent — L2 tests use a format-valid fixture digest and must
not wait for a real caduceus-lab publish. L3 (#929) consumes L2's field
names, ceilings, and `lab_eligible` composition verbatim; it must not
re-derive fork eligibility or invent single-phase shortcuts.

## 5. Test inventory

| Test file | What it proves | How run |
|---|---|---|
| `tests/eval/lab_taps_test.rs` | The six #871 pins: ordered executed-only tap rows (serial + batched), exact Σ/`batch_saving` reconciliation vs echoes, untapped-control band, prefix-only leakage pin, call-order-not-completion-order pin, labelled batch distribution, shared-sink multi-lane order, duplicate/inline-error no-row pin (§2.2) | `cargo nextest run --locked --all-targets --target-dir <dir> -j <6\|2> -E 'binary(lab_taps_test)'` (on `main` since #937) |
| `tests/review/engine_loop_test.rs` | Finder-loop harness behaviour over the same `run_finder_loop_with` signature (scripted client, fake executor, optional batching; serial-vs-batched serve order); production wrapper, no tap sink | Same, `-E 'binary(engine_loop_test)'` |
| `tests/eval/lab_soak_test.rs` | Full-engine live soak over SYN-L2 composites: arms A/B/C paired scoring vs seeded-defect gold, `l2-lab-soak-run/1` rows | Ignored by default. Live only with Jake's per-gate GO: §3.4 env + `cargo test --test lab_soak_test -- --ignored --exact lab_soak_live --nocapture` |
| `tests/unit/soak_l2_aggregates_test.py` (+ `soak_l2_aggregates.py`) | Offline aggregation: Wilson CIs, paired deltas, reconstructed nudge compliance (labelled proxy), spend sums and capture joins (§2.5) | `uv run pytest -q tests/unit/soak_l2_aggregates_test.py`; aggregator: `python3 tests/unit/soak_l2_aggregates.py <rows.jsonl> [--capture-dir DIR]` |
| `tests/unit/h0_aggregator_test.rs` | H0 aggregator mechanics over `LabTapRow { lane, round, duration_ms, binary_sha256 }`: duration shape, batch histogram; lab rows barred from gate verdicts | `-E 'binary(h0_aggregator_test)'` |
| `tests/review/capture_test.rs` | Capture-record assembly incl. the timing echoes taps reconcile against (`tool_exec_ms`, `batch_saving_ms`, `tool_rounds` presence rules) | `-E 'binary(capture_test)'` |
| `tests/review/lanes_test.rs` | Lane isolation, incl. `panicking_lane_isolates_without_payload_leak` (< 5 s) | `-E 'binary(lanes_test)'` — read the timing case per §3.3 before attributing a failure |
| `tests/finalize/commit_test.rs` | Commit config merge (`config_name_and_host_email_merge`) — the `GIT_CONFIG_GLOBAL` leak detector (§3.3) | As-is **and** `env -u GIT_CONFIG_GLOBAL … -E 'binary(finalize_commit_test)'`; report the pair |
| `tests/executor/lab_image_contract_test.rs` | **Planned (L1, gated)** static lab-image contract: digest pin, labels, non-root USER, no credential COPY, publish-job pins (§4.1) | `-E 'binary(lab_image_contract_test)'` once landed; no docker needed |
| `tests/config/lab_profile_test.rs` | **Planned (L2, gated)** profile/fork matrix: load refusals, ceiling default-deny, R33 independence pin, profile-less no-dispatch (§4.2) | `-E 'binary(lab_profile_test)'` once landed |
| `tests/oci_image_live_test.rs` | Generic clean-store pull + `verify_digest` live path L1 reuses for the first caduceus-lab publish | `CADUCEUS_OCI_LIVE=docker\|podman CADUCEUS_LIVE_TEST_IMAGE=ghcr.io/jrpbuilds/caduceus-lab@sha256:<64hex> …` — post-tag only |

## 6. Operator walkthrough

Local gate for a lab-touching change, end to end:

1. **Isolate.** Work in the lane worktree on its own branch; confirm
   the shared checkout is untouched. Pick the target dir (shared
   `<repo>/target` for Felix, dedicated `caduceus-targets/<lane>` for
   prep) and export `TMPDIR=$HOME/.cache/build-tmp`.
2. **Yield.** `pgrep -x cargo` / `pgrep -x cargo-nextest`: if another
   lane is building, wait (prep lane, `-j 2`) before starting yours.
   One cargo family at a time, always.
3. **Format.** Plain `cargo fmt`, then `cargo fmt --check`.
4. **Focus.** Run the slice's binaries first (e.g.
   `binary(lab_taps_test)`, `binary(engine_loop_test)`). A no-match
   filterset means fix registration/routing — not green.
5. **Lint.** `cargo clippy --locked --all-targets --target-dir <dir>
   -j <6|2> -- -D warnings`.
6. **Full census.** `env -u GIT_CONFIG_GLOBAL cargo nextest run
   --locked --all-targets --target-dir <dir> -j <6|2> --no-fail-fast`,
   plus the as-is result for anything the leak touches. Report both.
7. **Read failures like an operator.** Lanes timing case red under
   load ⇒ check loadavg, solo re-run, base control (§3.3). Leak-case
   red as-is but green clean-env ⇒ sandbox artefact, say so with the
   pair. Anything else red ⇒ it is yours until disproven.
8. **Python.** `uv run pytest -q tests/plugin/
   tests/integration/bridge_test.py` (and the aggregator test file
   for soak changes).
9. **Record verbatim.** Counts and rc per step (e.g. focused 16/16,
   full 5621 passed / 1 known-timing failed / 40 skipped) — never a
   bare "tests pass".
10. **Live lab (only when armed).** Soak spend needs Jake's
    per-gate GO (§3.4); Track L execution does not exist until
    §4's gates clear. When in doubt about a gate, stop and ask.

## 7. Open gaps and rebase notes

- **#871 landed.** Rebases cleanly onto `f4995076`; merged via #937
  (`a804fa9f`) after a gen-1 fix head (`32e6476c`) that restored
  `run_finder_loop_with` as the production wrapper, added the
  duplicate/inline-error no-row pin, and rewrote the leakage pin
  against an independent fold. The builder branch
  (`cursor/labtaps871-bf3b` @ `d114aba1`) is consumed.
- **Tap consumption follow-on.** Harness taps are not yet wired into
  `lab_soak_test` rows or the H0 aggregator `LabTapRow` input (§2.5).
- **Spend-ceiling provenance.** The 600/1800/1800 s values in §4.2
  are the lab programme's ruled per-profile ceilings, recorded on
  #928 (comment 7924499782) for entry gate E3. They remain configured
  values with require-at-load semantics — absent/0 refuses load and
  no production defaults are invented in code — until L2 lands.
- **#769 numbering.** The soak aggregator is cited as B4 (dispatch
  #769); its runner landed as PR #762. Verify the issue link at PR
  time.
- **L1 branch built; gate + rulings open.** `cursor/labphp927-bf3b`
  carries the `caduceus-lab` naming (`plugin-assets/lab-image`,
  `oci-lab-image` / `publish-lab` jobs) with docker build + smoke
  PASS (PHP 8.4.29, Composer 2.11.4, uid 10001, amd64, no
  entrypoint), throwaway-registry digest-pull PASS, and Python gate
  310 PASS; the Rust gate is still owed before its PR slot. Open
  rulings: tag string (J1, blocks publish), GHCR name (J5),
  PHP/base/Composer choices (F3), user/entrypoint contract (F4),
  #857 annotation ownership (F2). Flagged for the gate: the
  `debian:trixie-slim` amd64 digest equals the worker image pin
  (`110eb732…`); Composer pin `87eb088f…`; extensions
  `php8.4-{cli,mbstring,xml,curl,zip}`.
- **L2 rulings open.** Schema placement/naming (F5, pre-coding gate),
  ceilings posture (F6), effort type/default (F7/J4), network and
  resources modelling (F8/F9), `pull_policy` inheritance (F10),
  sandbox interaction (F11), shared digest validator (F12),
  `./`/`../` argv[0] rejection (F13), empty setup commands (F14).

Sources: #871 build report (branch `cursor/labtaps871-bf3b` @
`d114aba1`; landed via #937 @ `a804fa9f`, gen-1 fix `32e6476c`),
#927 L1 branch build (`cursor/labphp927-bf3b`, docker stage),
Phase 5 Track L build packets (#927/#928), the Phase 5
elaboration in `docs/architecture/caduceus-3.md` (#935), and
`AGENTS.md` lane rules.
