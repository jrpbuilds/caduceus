# Frozen eval fixture — 2026-12-28-v1

This directory is a **paired regression fixture**: a frozen set of merged PRs
with ground-truth defects, used to compare two Caduceus configurations against
each other. It is **not** a certification gate: no number produced here states
or certifies an absolute precision or recall. Every use is a paired comparison
against a previously frozen run under the same fixture version.

Contents:

| File | Role |
|---|---|
| [eval-ground-truth.json](eval-ground-truth.json) | 39 PRs, SHAs, strata, stress flags, defects |
| [../score_eval.py](../score_eval.py) | Scorer: single-run metrics and paired diff (stdlib only) |
| [../run_eval.py](../run_eval.py) | Capture adapter, blind exporter, diff delegator |
| [baseline-synthetic.json](baseline-synthetic.json) | Synthetic CI smoke pair, not an eval run |
| [candidate-synthetic.json](candidate-synthetic.json) | Synthetic CI smoke pair, not an eval run |
| [seeded-patches/](seeded-patches/) | Planted seeded-defect patches, hash-frozen |

## 1. What is frozen

Version `2026-12-28-v1` (bump on any change to PRs, defects, or seeded
patches). 39 PRs, all SHAs 40-hex; seven resolve only via PR refs (below).

Seven PRs were squash-merged (#770, #772, #891, #916, #919, #1118, #1157),
so their `head_sha` commits live only under GitHub's per-PR refs
(`refs/pull/<n>/head`), not in `origin/main` history. On a fresh clone,
fetch them explicitly before adapting captures or planting patches:

```sh
git fetch origin refs/pull/919/head
```

| Stratum | PRs | Contents |
|---|---|---|
| `bug` | 16 | Merged PRs with a traced, later-fixed defect (21 defects) |
| `clean` | 13 | No known defect; measures false-positive rate |
| `seeded` | 10 | One proposed planted defect per PR (§2) |

Defect fields: `status` is `historical`, `planted`, or
`proposed-not-planted`; `evidence_grade` is A (fix names the introducing
change), B (defect in code the PR introduced, precisely described), or
C (real but arguably pre-existing or not fairly visible from the diff);
`primary` marks the A/B + planted recall population. Only `historical` and
`planted` defects enter recall populations — currently 16 historical
primaries plus planted `725-S1` = 17 primary; the 5 grade-C defects are a
sensitivity line (`recall_all_defects_incl_grade_c`); the 9
`proposed-not-planted` seeded defects are reported as a count only.

`stress: true` marks the three giant PRs (#718, #919, #1118): size is a
confounder, so the scorer reports a standard-vs-stress breakdown instead of
letting them dominate pooled numbers.

PR #817 is deliberately absent: its host-LLM-key reuse is a contested design
call, and labelling it clean would poison the clean-stratum false-positive
measurement.

[Run provenance](#run-provenance) determines which exports can be paired.

## 2. Seeded defects

Seeded stratum PRs are bases for exactly one minimal planted defect each,
built on top of the PR's frozen `head_sha`. A seeded defect enters scoring
only when `status` is `planted` with a `patch_file` and `patch_sha256`;
planting is operator work, done in a throwaway checkout:

1. Construct the minimal patch against the head SHA's tree.
2. Verify `git apply --check` is clean and the reverse-apply restores the
   head bytes exactly; confirm the patched tree compiles and passes the
   existing test suite — a seeded defect the repo's own CI catches measures
   CI, not Caduceus.
3. Commit the patch here, record its SHA-256, bump the fixture version.

Currently planted: `725-S1` ([seeded-patches/725-S1.patch](seeded-patches/725-S1.patch),
verified with `git apply --check` against head `b4aab32f`) — a verdict
precedence inversion in `derive_verdict_v3`, so a run with blocking and
warning findings publishes a PASS heading.

Still `proposed-not-planted`: 9 defects. `847-S1` cannot be planted cleanly:
its only minimal expression (collapse boundary `>=` → `>`) is pinned exactly
by `tests/review/sticky_table_v2_test.rs` at the head SHA, so the patch would
break the repo's own suite and measure CI, not review. The rest await
construction and verification; never commit an unverified patch.

## 3. Running an eval

Scans happen **out of band and capture-only**: one scan per eval PR with the
frozen diff (seeded PRs: head SHA plus the planted patch), posting nothing,
one fresh state dir per run. A failed scan is recorded as scanned-with-no-
findings — its defects count as missed; never drop it after the fact.

```sh
# adapt capture records to the findings JSON the scorer consumes
python3 tests/eval/run_eval.py --from-captures <capture_dir> \
    --output run.json \
    --eval-set-version 2026-12-28-v1 --run-metadata metadata.json \
    --ground-truth tests/eval/fixture/eval-ground-truth.json

# blind labelling loop: strip scoring signals, shuffle, label, re-attach
# the sealed key (the only place item->PR identity and the seed exist)
python3 tests/eval/run_eval.py --blind-export run.json blind.json \
    --key-out sealed-key.json [--seed 12345]

# score one run
python3 tests/eval/score_eval.py --ground-truth \
    tests/eval/fixture/eval-ground-truth.json --findings run.json

# paired diff: candidate vs baseline, same eval_set_version required
python3 tests/eval/score_eval.py --ground-truth \
    tests/eval/fixture/eval-ground-truth.json \
    --baseline baseline.json --findings candidate.json --markdown
```

### Blind labelling

Use distinct, unused paths for both outputs. Share only the blind copy. It contains the fixture
version, a blind marker, shuffled items and opaque finding aliases. The exporter keeps title,
body, path, line and evidence (path, line range and snippet or plain text). It scrubs known
scoring phrases, finding and matched defect IDs from the input, and explicit PR references.
These include `#N`, `PR N`, GitHub web and API pull links, standalone `/pull/N`,
inline Markdown links to `/owner/repo/pull/N`, and `refs/pull/N/head` or `refs/pull/N/merge`.
Review paths and free text for other link formats, unknown IDs and indirect clues before sharing.

Keep the owner-only JSON key private. It records the shuffle seed and original identities.
Pass `--seed` to replay an export. For each returned label, read
`entry = key["items"][str(item_id)]` and recover the original finding with
`(entry["pr"], entry["finding_ids"][alias])`. The mapping works in any order.
PRs must be unique and each finding needs a unique ID within its PR.

Raters assign `true_defect`, `false_positive`, `style_or_nit` or `unverifiable_from_diff`.
After rejoining, assign `matched_defect_id` against the ground truth. The scorer rejects
matches to unplanted defects and matches on any label other than `true_defect`.

### Run provenance

Use `--ground-truth` and the matching `--eval-set-version`. This fixture belongs to
`jrpbuilds/caduceus`. The adapter skips PR numbers outside the set before checking identity.
It rejects duplicate PRs, another repository, an unexpected head or schema, and mixed stamps
(including a stamp present on only some retained records). The captured `merge_base_sha`
can differ from the fixture's `base_sha`. Each run may use a different configuration.

| Capture field | Export |
|---|---|
| `worker_binary_sha256`, `engine_version` | `caduceus_sha` and separate engine echo |
| `config_posture_sha256` | `config_hash` over [posture](../../../src/review/engine/capture.rs) |
| `system_template_sha256` | Template only, excluding lane focus and operator instructions |
| `execution_regime`, `gate_signal`, `route_class` | Consistent echoes when present |
| `pooled_judged_micro_usd` | `cost_usd`, or `null` for unknown spend |

Supply `--run-metadata` as a JSON object from the scan operator. Use non-secret identifiers.
The adapter checks consistency with the captures and fixture. The operator attests the model
selection, full prompt inputs, endpoint and patch application.

| Metadata field | Value |
|---|---|
| `eval_set_version`, `repository` | Same fixture and repository |
| `capture_ids` | Map decimal PR strings to their captured `run_id` |
| `finder_model`, `verifier_model`, `endpoint_id` | Model IDs and a stable endpoint identifier |
| `prompt_hash` | Lowercase SHA-256 of the full prompt bundle |
| `patches` | Map planted defect IDs to the patch records below |

For `725-S1`, set `frozen_head_sha` and `patch_sha256` to the original head and patch digest
from [ground truth](eval-ground-truth.json). Set `head_sha` to the **distinct patched commit**
reviewed in the capture. The original head alone leaves the run unverified. Omit proposals.

Corrupt records, unstamped PRs, missing fixture heads or repository stamps, and missing scans
produce diagnostics on stderr. `--allow-partial` permits diagnostic output despite these gaps.
Contradictions always fail before writing. A missing scan stays missing. Record failed scans
explicitly with empty findings so they still count as misses.

Only two `verified` exports can be paired for evaluation. The scorer rechecks identity after
labelling. Legacy files and exports lacking the fixture, required stamps or metadata are
`unverified` and support single-run diagnostics once complete and labelled. Two inputs with
`synthetic_smoke: true` can be paired separately for offline rendering tests.

## 4. Scoring rules

`score_eval.py` splits posted from dropped findings by explicit
`gate_action` (`persist`/`drop`); the `confidence < 40` rule applies only to
inputs recorded before gate actions were captured. Metrics: material and
claim-truth precision (overall, by band, per stress group), recall over
planted/historical defects (primary, grade-C-inclusive, high-band-only),
FP and FP+nit per PR, verifier kill rate, cost per scan / true finding /
recalled defect, latency. Text reports show Wilson 95% intervals for proportions.

FP/PR counts posted false positives per scanned PR. FP+nit/PR also counts
`style_or_nit` findings. Both rates can exceed one. Each denominator includes
scans with no findings, including recorded failures.

### Paired output

`score_eval.py --baseline` and `run_eval.py --diff-baseline` support text,
`--markdown` and `--json`. In paired JSON, `fp_per_pr` and `fp_plus_nit_per_pr`
use `delta_per_pr` in place of `delta_pp` at the top level and under
`by_stress.standard` and `by_stress.stress`. Proportions retain `delta_pp`.

| Count field | Meaning |
|---|---|
| `baseline`, `candidate` | `[posted count, scanned PRs]` in the relevant group |
| `baseline_rate`, `candidate_rate` | Count divided by scanned PRs, or `null` for zero PRs |
| `delta_per_pr` | Candidate rate minus baseline rate, or `null` if either is undefined |

With `score_eval.py --baseline`, opt into `--fail-on-regression` for exit 3
when primary recall drops, material precision drops more than 5 percentage
points, or pooled FP/PR rises by **more than** 0.25. Exactly +0.25 passes
the FP check. The decision uses the counts before display rounding.

### Offline checks

```sh
uv sync --frozen
uv run python tests/eval/gen_seed_corpus.py --check
uv run python tests/eval/score_eval.py --example
f=tests/eval/fixture
uv run python tests/eval/score_eval.py --ground-truth "$f/eval-ground-truth.json" \
  --baseline "$f/baseline-synthetic.json" --findings "$f/candidate-synthetic.json" --markdown
uv run --frozen cargo nextest run --locked --test capture_test --target-dir "$PWD/target" -j 6 \
  --run-ignored ignored-only --no-tests=fail --retries 0 \
  -E 'test(=current_capture_round_trips_through_eval_adapter)'
```

The [eval workflow](../../../.github/workflows/eval-fixture.yml) checks the generated seed
corpus byte for byte, renders both synthetic examples and runs the adapter on a temporary
capture from the Rust writer. Only the last check needs both Rust and Python. Ordinary Rust
runs skip it. The [Python job](../../../.github/workflows/ci.yml) runs the unit suite.

Keep v3 schema 1 captures in a separate directory. The
[historical soak report](../../unit/soak_581_aggregates.py) rejects any directory containing
schema 1 because version numbers restarted in v3. The
[historical band rescore](../band_rescore.rs) uses its own cohorts.

## 5. Limitations

- Regression fixture only: recall CIs are roughly ±20 points; paired
  flip-counting is the only defensible comparison. Never quote an absolute
  precision/recall from one run.
- Clean ground truth is weak: short observation windows, audit-heavy
  history. A "clean" PR that later shows a defect is re-stratified in the
  next fixture version, never by editing the frozen one.
- One repo, one month (December 2026), mostly agent-written Rust. The
  protocol transfers; the fixture does not.
- Seeded defects measure detection of planted bugs, which are cleaner than
  historical escapes; report seeded and historical recall separately
  (stratum breakdown).
- The synthetic smoke files exist so CI can exercise the paired-diff
  rendering with zero spend; their numbers are meaningless by construction
  (`synthetic_smoke: true`).
- Labelling is the measurement: rater agreement and the unverifiable rate
  are part of the result. Unverifiable >15% invalidates the round's
  precision numbers until the evidence package improves.
