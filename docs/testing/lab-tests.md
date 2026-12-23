# Lab tests: ordered call taps and soak aggregation

This document describes the lab tests in this repository: what exists
today and how they are performed locally. It is the operator
reference for the H0-TAP ordered lab call taps (#871) and the L2 soak
runner and aggregator.

Status at a glance (2026-12-22, Europe/London):

| Surface | State |
|---|---|
| Ordered lab call taps (#871) | Landed on `main` via #937 (`a804fa9f`; gen-1 fix `32e6476c`) |
| L2 soak runner + aggregator | On `main`; runner is env-gated and spends nothing by default |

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
  on the focused run).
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
rebase.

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
uv run pytest -q tests/unit/review_harness_self_test.py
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

**Resolved timing failure (formerly known-failing).**
`lanes_test::panicking_lane_isolates_without_payload_leak` asserted a
panicking-lane `run_engine` completes in < 5 s
(`tests/review/lanes_test.rs:1440`). Root cause measured
2026-12-23: panic isolation itself completes in ~0.1 s (finder
stage ~85 ms); the elapsed window was dominated by capture
assembly's worker-binary sha256 stamp — hashed once per process,
a ~218 MB read+hash for this debug test binary, 5.4 s of the
5.5–6.2 s totals measured at load average 9–32. The stamp landed
2026-12-21, after the 5 s budget was set (2026-12-17), so the
budget predated the fixed cost. Budget raised to 8 s with the
evidence recorded at the assertion; the assertion is retained
and stays under the test's 10 s outer timeout. If it fails
again: check load, re-run solo, and compare against a base
control before attributing the failure.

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

