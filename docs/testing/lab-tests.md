# Lab tests: ordered call taps and soak aggregation

The ordered lab call taps and the L2 soak runner/aggregator: what exists and
how they are run locally. Tap rows and soak rows are lab mechanics evidence
only — they never feed a production gate; production gate evidence comes
from the capture timing echoes (§2.3).

## 1. Vocabulary

- **Lab tap** — one ordered row per executed tool call in a lab finder
  run: `(lane, round, tool, path argument, duration)`.
- **Echo** — the timing aggregates the production loop already stamps
  into `FinderLoopStats` and persists on the capture record
  (`tool_exec_ms`, `batch_saving_ms`, `tool_rounds`).
- **Soak** — full-engine live lab runs over the frozen SYN-L2
  composite corpus, scored against seeded-defect gold, aggregated
  offline. Soak spend is opt-in per run (§3.1).

## 2. What exists

### 2.1 Ordered lab call taps

The seam lives in `src/review/engine/loop.rs`:

| Item | Shape |
|---|---|
| `LabCallTap` | `{ lane: String, round: u32, tool: String, path_arg: Option<String>, duration_ms: u64 }` |
| `LabTapSink` | `Arc<Mutex<Vec<LabCallTap>>>` — append-only, shared across lanes |
| `new_lab_tap_sink()` | Fresh empty sink for one lab run |
| `lab_path_arg(tool, args)` | Principal argument: `path` for `read_file`/`file_diff`, `pattern` for `search`, `prefix` for `list_files`; `None` when absent or non-string |
| `record_lab_tap(...)` | Poison-tolerant push: a poisoned sink recovers the vec and keeps recording; observation must never fail a lane |
| `run_finder_loop_with_taps(..., lab_taps: Option<&LabTapSink>)` | Tap-recording loop entry point (lab harnesses). `run_finder_loop_with` keeps its pre-tap signature as a `None`-sink wrapper — production (`src/review/engine/mod.rs`) calls the wrapper, so no production caller threads a lab argument |

`round` is the loop's 0-based round index; taps record at the executed
call's serve point — the timed executor await when serial, the
reply-order serve loop when batched, so rows stay in call order even
when batched completions reorder. Only executed calls produce a row:
single-flight duplicates share their leader's row, and inline
malformed/unknown errors and stubbed calls produce none. Taps never
enter `FinderLoopStats` or the capture record, and production always
passes `None`.

### 2.2 The six pins (`tests/eval/lab_taps_test.rs`)

The harness is self-contained: a slim git fixture (bare mirror + production
prep/tool schemas) behind a scripted `FakeClient`, a `DelayedExecutor` on
the `ToolExecutor` delay seam, and a completion-order log the fixtures
assert against. The shared loop harness `tests/review/engine_loop_test.rs`
drives the identical loop body through the production `None`-sink wrapper;
the lab harness threads the tap sink through `run_finder_loop_with_taps`.

| Pin | What it proves |
|---|---|
| `lab_taps_record_every_execution_in_call_order_serial` | Every execution records a row, in call order, with exact fields and per-tool principal-argument extraction; serial-wall reconstruction reconciles against an untapped control run |
| `lab_taps_batch_distribution_labelled_and_reconstructs_serial_wall` | Tap Σ and per-round `Σ − max` reconstruct the echoed aggregates exactly; `batch_distribution()` carries the lab-mechanics-only label |
| `lab_taps_leakage_prefix_only_prediction` | A predictor at time *t* uses only taps ≤ *t* and cannot see future fixture reads |
| `lab_taps_call_order_not_completion_order_batched` | Tap order is call order, not completion order, even when a gated executor releases completions reversed |
| `lab_taps_multi_lane_shared_sink_preserves_per_lane_order` | One shared sink across concurrent lanes preserves per-lane order; each lane's Σ reconciles with its own echo |
| `lab_taps_duplicate_and_inline_error_emit_no_row` | Executed-only set under batching: duplicates and inline errors emit no row; taps reconcile with the echoes |

### 2.3 Capture/echo reconciliation

The production loop times executed tool calls into `FinderLoopStats`, and
capture assembly (`src/review/engine/capture.rs`) persists the per-lane
timing echoes on the capture record:

| Echo field | Meaning | Presence rule |
|---|---|---|
| `tool_exec_ms` | Σ of timed executor wall (ms); malformed/stubbed calls excluded | `Some(0)` = nothing timed on a launched lane; `None` = not echoed, never read as 0 |
| `model_send_ms` | Σ of `complete()` wall incl. in-client retries/backoff | Same as `tool_exec_ms` |
| `batch_saving_ms` | Per tool-bearing round, Σ durations − max (a one-call round saves 0) | `Some(0)` = echoed zero saving; `None` = not echoed |
| `tool_rounds` | Rounds executing ≥1 tool call | `0` = none (single-shot lanes) |

Because taps and echoes consume the same measured durations over the same
executed-only set, reconciliation is exact equality, not a statistical
band: Σ of tap `duration_ms` per lane == echoed `tool_exec_ms`; Σ over
`(lane, round)` groups of (`Σ − max`) == echoed `batch_saving_ms`; tap row
grouping == echoed `tool_rounds` discipline. A change that breaks
executed-only parity fails these equalities loudly.

### 2.4 L2 soak runner and aggregators

**Runner — `tests/eval/lab_soak_test.rs`.** Full-engine live runs
(`run_engine` over production assemblies and a fixture repo) over the
frozen SYN-L2 composite corpus, scored against seeded-defect gold.
Paired arms: A control (path order, nudge off), B order-only
(production priority order), C order + nudge. Ignored by
default; nothing in this lane spends unless explicitly armed (§3.1).
Each run appends one JSONL row (schema `l2-lab-soak-run/1`); the runner
does not aggregate into a ruling.

**Aggregator — `tests/unit/soak_l2_aggregates.py`** (pins in
`tests/unit/soak_l2_aggregates_test.py`). Pure, offline, read-only over
`l2-lab-soak-run/1` rows: per-arm defect found/missed with Wilson CIs,
paired arm deltas, reconstructed nudge compliance (a labelled proxy),
and spend sums. Optional capture join (`--capture-dir DIR`): rows join
captured `run-*.json` by `run_id` when present, else by exact
lane-signature only when unique; ambiguous rows stay unjoined and are
counted. Defaults: `$CADUCEUS_LAB_SOAK_OUT` or `./lab-soak-runs.jsonl`.

**Aggregator tap shape — `tests/unit/h0_aggregator.rs`.** The H0
aggregator consumes a narrower tap row, `LabTapRow { lane, round,
duration_ms, binary_sha256 }`, and prints lab mechanics only; lab
numbers are barred from gate verdicts there. Feeding it `LabCallTap`
rows is a field projection — not yet wired.

## 3. Running the lab tests locally

Build rules — `TMPDIR`, target dirs, one cargo family at a time, and the
fmt/clippy/nextest/pytest gate commands — live in
[AGENTS.md](../../AGENTS.md) and are not repeated here. Lab-specific
practice:

- Run the focused lab binaries before the full suite, so a tap-seam
  regression fails fast: `cargo nextest run --locked --all-targets -E
  'binary(lab_taps_test)'` (same shape for `engine_loop_test`).
- A filterset that matches no binary is an error to investigate (every
  test binary is registered explicitly under `[[test]]` in `Cargo.toml`,
  so an unregistered file never builds) — never evidence of green.
- **`GIT_CONFIG_GLOBAL` leak.** Sandboxes may export
  `GIT_CONFIG_GLOBAL` into inherited git-subprocess environments,
  overriding host identity discovery; failures it explains pass under
  `env -u GIT_CONFIG_GLOBAL`. Never report an as-is failure without its
  clean-env control.
- Timing-sensitive tests under machine co-tenancy can run slower: check
  load, re-run solo, and compare against a base control before
  attributing a failure to the change under test.

### 3.1 Performing a live soak run (spending, opt-in)

The soak runner is ignored by default and spends nothing; a live run
requires explicit maintainer sign-off per gate and the live env (see the runner header):

```bash
CADUCEUS_LAB_SOAK_LIVE=1 CADUCEUS_LLM_BASE_URL=<v1 url> \
CADUCEUS_LLM_API_KEY=<key> \
cargo test --test lab_soak_test --target-dir <target-dir> -- \
  --ignored --exact lab_soak_live --nocapture
```

Optional env: `CADUCEUS_LAB_SOAK_CASES` (case ids, zone letters, or
`all`), `CADUCEUS_LAB_SOAK_ARMS` (subset of `a,b,c`),
`CADUCEUS_LAB_SOAK_REPEATS`, `CADUCEUS_LAB_SOAK_MODEL` /
`_VERIFIER_MODEL`, `CADUCEUS_LAB_SOAK_OUT` (JSONL row path, default
`lab-soak-runs.jsonl`). Aggregate offline:

```bash
uv run pytest -q tests/unit/soak_l2_aggregates_test.py   # aggregator pins
python3 tests/unit/soak_l2_aggregates.py lab-soak-runs.jsonl [--capture-dir DIR]
```
