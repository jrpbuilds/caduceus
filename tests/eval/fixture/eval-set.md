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

A scored run is identified by the fixture version plus per-PR SHAs, the
Caduceus binary SHA, engine, full config hash (budget preset, ceilings,
`min_display_confidence`), finder/verifier model IDs and endpoint, and the
prompt hashes. Anything else that changes mid-run invalidates the run.
`score_eval.py` refuses a ground-truth/run version mismatch.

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
    --eval-set-version 2026-12-28-v1 \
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

`--blind-export` strips confidence, band, severity, verifier, gate metadata,
remediation, the label/matched answers themselves, and PR identity,
regex-scrubs severity/confidence leakage from text fields, and shuffles
items before assigning `item_id` — the output order never leaks fixture
order, and the item→PR join plus the shuffle seed exist only in
`--key-out` (required; pass `--seed` for a reproducible order). Labels
(`true_defect`, `false_positive`, `style_or_nit`, `unverifiable_from_diff`)
are attached by raters who never see bands; `matched_defect_id` is assigned
afterwards against the ground truth. The scorer rejects a
`matched_defect_id` referencing an unplanted defect and any `matched_defect_id`
on a non-`true_defect` finding.

The capture adapter maps `caduceus_sha` from `worker_binary_sha256`
(falling back to `engine_version` on pre-stamp captures) and `config_hash`
from `config_posture_sha256` (empty on older captures that predate the stamp). A capture
with no `pooled_judged_micro_usd` adapts to
`cost_usd: null` (unknown spend), never 0. Corrupt records, unstamped
captures, and missing ground-truth PRs are refused with a non-zero exit
unless `--allow-partial` is passed; problems are always listed on stderr.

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

CI (`.github/workflows/eval-fixture.yml`) runs the unit tests, the scorer's
`--example`, and a paired diff over the synthetic smoke pair on every PR
touching packs, engine, gate, config, or `tests/eval/` — a zero-spend
rendering smoke test, not an eval.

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
