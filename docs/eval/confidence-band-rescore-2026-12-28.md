# Confidence band rescore — sensitivity dataset (2026-12-28)

Deterministic, zero-LLM-spend sensitivity rescore over 401 pre-3.0.0 review captures
(schemas 13–17, collected 2026-12-19 through 2026-12-27). It evaluates
`GATE_HIGH_MIN` / `GATE_DROP_MIN` around the shipped `(70, 40)` bands
([`src/review/gate.rs`](../../src/review/gate.rs)). Raw output:
[confidence-band-rescore-2026-12-28.json](confidence-band-rescore-2026-12-28.json)
(schema `band-rescore/1`, deterministic, no timestamps).

This dataset does not change any band constant. In `v3.0.0`, the gate defaults to
`severity_verdict` mode, while `GATE_HIGH_MIN = 70` and `GATE_DROP_MIN = 40` remain
unchanged for `confidence_bands` mode. Every band value in this report is a
sensitivity measurement around `(70, 40)`, not a recommendation or adoption.

## Method

The tool (`tests/eval/band_rescore.rs`, pins and operator entrance in
`tests/eval/band_rescore_test.rs`) projects each captured gate row
(`clusters[].representative` + `dropped[]`) into the exact
[`GateInput`](../../src/review/gate.rs) fields the production gate
consumed — pre-gate regime from the recorded stratum, effective
severity, finder confidence, verifier verdict/confidence/
`category_agrees` (or error class), evidence resolved/`union_n` — and
re-decides it with the **production `gate()`** at every band pair on
the grid. No re-implementation of gate semantics is involved.

- **Grid**: 104 pairs — `high_min` 50..=95 by 5, `drop_min` 25..=90
  by 5, `drop_min <= high_min`. All pairs are reported; no argmax
  selection is performed.
- **Identity anchor**: the recorded `gate_action`/`gate_reason` at
  `PRODUCTION_BANDS` (70, 40) must reproduce exactly; a mismatch
  would invalidate the cohort's grid. Result below: 881/881 matched.
- **Bootstrap**: whole-capture resampling (PR-group = the unit),
  10,000 replicates, seed 20261228, percentile [2.5%, 97.5%];
  zero-denominator units and replicates excluded and counted
  (semantics mirror `tests/unit/h0_aggregator.rs`). CIs quantify
  sampling spread of the flip rates only — they are not accuracy
  intervals.
- **Cohorts never pooled**: `primary` = capture schema 13 exactly;
  `extension` = schemas 14–17 (the same engine accruing until the
  2026-12-27 v3.0.0 reset). PR-group captures only: identity fields
  (`pull_request`, head stamps) do not exist before schema 13, so
  earlier captures are unjoinable and excluded.

## Inputs

Inputs were 650 persisted review capture files (`run-*.json`, extracted
2026-12-28): 611 pre-3.0.0-reset captures plus 39 post-reset schema-1
captures (counted outside cohort). Raw captures remain operator-local
and are not committed to the repository.

| Counted | n |
|---|---|
| Files read | 650 |
| Unparseable | 0 |
| Excluded: no `pull_request` (identity-less, schema < 13) | 210 |
| Outside cohorts (post-reset schema 1) | 39 |
| `primary-schema13` captures (69; 56 with rows) | 69 |
| `extension-schema14-17` captures (332; 274 with rows) | 332 |

Cohort census (outcome rows = verifiable rows with a verifier
outcome; the gate's decision unit is the cluster representative):

| Cohort | Outcome rows | Verifier error rows | Static-exempt rows | Confirmed | Refuted | Uncertain |
|---|---|---|---|---|---|---|
| primary-schema13 | 167 | 0 | 8 | 50 | 23 | 94 |
| extension-schema14-17 | 699 | 0 | 7 | 226 | 122 | 351 |

Final-confidence occupancy over outcome rows (the bands act on
`final = min(finder, verifier)`):

| Bucket | primary | extension |
|---|---|---|
| < 40 (production drop band) | 9 | 44 |
| 40–54 | 51 | 246 |
| 55–69 | 89 | 331 |
| 70–100 | 18 | 78 |

Verifier models reported on outcome rows: primary is uniformly
`claude-haiku-5.5` (167/167); extension is 678 `claude-haiku-5.5` +
21 `gemini-helium` (not split out further). Capture schema versions:
primary [13]; extension [14, 15, 16, 17].

## Production identity

At the shipped pair (70, 40) every projected row reproduces its
recorded decision:

| Cohort | Rows checked | Matched | Mismatches | Projection failures |
|---|---|---|---|---|
| primary-schema13 | 175 | 175 | 0 | 0 |
| extension-schema14-17 | 706 | 706 | 0 | 0 |

The 15 non-outcome rows in each check (8 + 7 static-exempt) are
band-invariant pass-throughs. No `static_path_guard` rows, no
verifier-error rows, no gate-off/legacy rows exist in these cohorts.

## Structural result: `drop_min` carries every decision flip

Across all 104 grid pairs, the (suppressed, recovered) counts depend
**only** on `drop_min`; `high_min` changes the reason and severity
caps (confirmed-high vs band-hold persist rows) but never the
persist/drop action on this corpus. Suppression is always a band
row dropped because `drop_min > final`; recovery is always a
recorded `below_drop_band` row re-persisted because
`drop_min <= final` (verified per pair: recovered reasons are
`below_drop_band` only, never `refuted` — refuted rows are
band-invariant). The full 104-pair grids with per-verdict splits
and CIs are in the JSON; the collapse below is exact.

| `drop_min` | primary: suppressed | primary: recovered | ext: suppressed | ext: recovered |
|---|---|---|---|---|
| 25 | 0 | 7 | 0 | 37 |
| 30 | 0 | 5 | 0 | 34 |
| 35 | 0 | 3 | 0 | 23 |
| **40 (shipped)** | **0** | **0** | **0** | **0** |
| 45 | 7 | 0 | 38 | 0 |
| 50 | 27 | 0 | 119 | 0 |
| 55 | 45 | 0 | 198 | 0 |
| 60 | 89 | 0 | 385 | 0 |
| 65 | 116 | 0 | 453 | 0 |
| 70 | 124 | 0 | 472 | 0 |
| 75 | 128 | 0 | 504 | 0 |
| 80 | 131 | 0 | 517 | 0 |
| 85 | 133 | 0 | 532 | 0 |
| 90 | 137 | 0 | 537 | 0 |

Named pairs, with whole-capture bootstrap CIs on the flip rates
(denominator = outcome rows; excluded zero-outcome units: 13 of 69
primary, 59 of 332 extension):

| Pair | primary suppressed (rate, CI) | primary recovered (rate, CI) | ext suppressed (rate, CI) | ext recovered (rate, CI) |
|---|---|---|---|---|
| (70, 40) shipped | 0 (0.0, [0, 0]) | 0 (0.0, [0, 0]) | 0 (0.0, [0, 0]) | 0 (0.0, [0, 0]) |
| (70, 45) | 7 (4.2%, [1.6, 7.3]) | 0 | 38 (5.4%, [3.8, 7.2]) | 0 |
| (70, 35) | 0 | 3 (1.8%, [0, 3.9]) | 0 | 23 (3.3%, [2.0, 4.7]) |
| (70, 30) | 0 | 5 (3.0%, [0.6, 5.7]) | 0 | 34 (4.9%, [3.3, 6.5]) |
| (70, 25) | 0 | 7 (4.2%, [1.6, 7.4]) | 0 | 37 (5.3%, [3.7, 7.0]) |
| (70, 50) | 27 (16.2%, [10.9, 21.9]) | 0 | 119 (17.0%, [14.1, 20.1]) | 0 |

Suppressed verdict splits at (70, 45): primary 4 confirmed / 3
uncertain; extension 11 confirmed / 27 uncertain. At (70, 50):
primary 10 confirmed / 17 uncertain; extension 26 confirmed / 93
uncertain.

## Per-capture agreement/confusion data

"Confusion" here = per-capture decision changes against the recorded
production decision, at the six neighbouring pairs of (70, 40): the
four cardinal neighbours plus the diagonals (65, 35) and (75, 45)
(`suppressed+recovered`). The primary cohort (schema 13) is listed
per capture; the extension cohort's per-capture rows are in the JSON
(summarised per day below).

Rows: `outcome` = verifiable outcome rows; verdicts C/R/U;
occupancy `<40 / 40-54 / 55-69 / 70-100`.

| Run id | PR | Date | Deg | Outcome | C/R/U | `<40`/`40-54`/`55-69`/`70+` | (65,35) | (65,40) | (70,35) | (70,45) | (75,40) | (75,45) |
|---|---|---|---|---|---|---|---|---|---|---|---|---|
| `01MA7QSR2BNK682FQKPST1R7JY` | 18 | 2026-12-19 | n | 1 | 1/0/0 | 0/0/1/0 | 0+0 | 0+0 | 0+0 | 0+0 | 0+0 | 0+0 |
| `01MA7QWVVP6P0VSV40H4TSABRS` | 19 | 2026-12-19 | n | 2 | 1/0/1 | 0/1/1/0 | 0+0 | 0+0 | 0+0 | 0+0 | 0+0 | 0+0 |
| `01MA7QYFV5SSJ8MDSY1GA8WYSV` | 20 | 2026-12-19 | n | 1 | 1/0/0 | 0/0/1/0 | 0+0 | 0+0 | 0+0 | 0+0 | 0+0 | 0+0 |
| `01MA7R0C4FQRW8P7YHSTZGTP8K` | 24 | 2026-12-19 | n | 2 | 1/0/1 | 0/1/1/0 | 0+0 | 0+0 | 0+0 | 0+0 | 0+0 | 0+0 |
| `01MA7R1J43N2A7YSF2PYZQ0QBJ` | 26 | 2026-12-19 | n | 1 | 0/1/0 | 0/1/0/0 | 0+0 | 0+0 | 0+0 | 0+0 | 0+0 | 0+0 |
| `01MA7R2PDABZG4FTZ676S3WKW2` | 31 | 2026-12-19 | Y | 3 | 1/0/2 | 1/2/0/0 | 0+0 | 0+0 | 0+0 | 1+0 | 0+0 | 1+0 |
| `01MA7R5162B9C00077NP7EWWC2` | 32 | 2026-12-19 | n | 2 | 1/0/1 | 0/1/1/0 | 0+0 | 0+0 | 0+0 | 0+0 | 0+0 | 0+0 |
| `01MA7R85Y0K3AQ6FRCPVGV2QSB` | 7 | 2026-12-19 | n | 2 | 0/0/2 | 1/0/1/0 | 0+0 | 0+0 | 0+0 | 0+0 | 0+0 | 0+0 |
| `01MA7RB9D0PAF54962V1DPTJBC` | 5 | 2026-12-19 | n | 4 | 0/2/2 | 0/1/2/1 | 0+0 | 0+0 | 0+0 | 0+0 | 0+0 | 0+0 |
| `01MA7RDDF9GDX1ZRQE7JNA6V8Z` | 33 | 2026-12-19 | n | 2 | 0/0/2 | 0/1/1/0 | 0+0 | 0+0 | 0+0 | 0+0 | 0+0 | 0+0 |
| `01MA7RE9VWRF3WHYR5G8DX341T` | 32 | 2026-12-19 | n | 6 | 0/1/5 | 1/3/2/0 | 0+1 | 0+0 | 0+1 | 0+0 | 0+0 | 0+0 |
| `01MA7RWF93MX83VS45MMZB24HF` | 13 | 2026-12-19 | n | 2 | 0/0/2 | 1/0/1/0 | 0+0 | 0+0 | 0+0 | 0+0 | 0+0 | 0+0 |
| `01MA7SWAP6ZBG72GYJFMGJ77FB` | 31 | 2026-12-19 | n | 1 | 0/0/1 | 0/0/1/0 | 0+0 | 0+0 | 0+0 | 0+0 | 0+0 | 0+0 |
| `01MA7SZWFWVXADVDXX30PA5ZHR` | 33 | 2026-12-19 | n | 2 | 0/1/1 | 0/1/1/0 | 0+0 | 0+0 | 0+0 | 0+0 | 0+0 | 0+0 |
| `01MA7T0RHF2YA18VSBR5XC8J11` | 750 | 2026-12-19 | n | 5 | 2/1/2 | 1/2/1/1 | 0+0 | 0+0 | 0+0 | 1+0 | 0+0 | 1+0 |
| `01MA7T232QZNQPK3845GEGF8SQ` | 32 | 2026-12-19 | n | 4 | 1/0/3 | 0/1/3/0 | 0+0 | 0+0 | 0+0 | 0+0 | 0+0 | 0+0 |
| `01MA7T71R58SXY45DSMKHX35DN` | 761 | 2026-12-19 | n | 2 | 2/0/0 | 1/1/0/0 | 0+0 | 0+0 | 0+0 | 1+0 | 0+0 | 1+0 |
| `01MA7TA8PMKH2Z4MFNVR9HKG6B` | 771 | 2026-12-19 | n | 1 | 0/0/1 | 0/0/1/0 | 0+0 | 0+0 | 0+0 | 0+0 | 0+0 | 0+0 |
| `01MA7TY7C9DT5FXT4Q856R98RY` | 31 | 2026-12-19 | n | 2 | 1/0/1 | 0/2/0/0 | 0+0 | 0+0 | 0+0 | 1+0 | 0+0 | 1+0 |
| `01MA7V5VPGP0BBR6QTBHW1A1HC` | 32 | 2026-12-19 | n | 5 | 2/0/3 | 0/3/2/0 | 0+0 | 0+0 | 0+0 | 1+0 | 0+0 | 1+0 |
| `01MA7VDXRKG00D8HGV8SM0KTAH` | 750 | 2026-12-19 | n | 3 | 1/1/1 | 1/2/0/0 | 0+0 | 0+0 | 0+0 | 0+0 | 0+0 | 0+0 |
| `01MA7X6Z454X2M8V6TAT1026XA` | 750 | 2026-12-19 | Y | 2 | 0/0/2 | 0/0/2/0 | 0+0 | 0+0 | 0+0 | 0+0 | 0+0 | 0+0 |
| `01MA7XFG7VCPCK526RKVF6GWMZ` | 761 | 2026-12-19 | n | 1 | 1/0/0 | 0/1/0/0 | 0+0 | 0+0 | 0+0 | 0+0 | 0+0 | 0+0 |
| `01MA7ZJBM6NQD7EPSAYQBCXET0` | 750 | 2026-12-19 | n | 5 | 1/1/3 | 0/3/2/0 | 0+0 | 0+0 | 0+0 | 1+0 | 0+0 | 1+0 |
| `01MA7ZXMZ2Q8DGV9WQZ8S88BW5` | 761 | 2026-12-19 | n | 1 | 1/0/0 | 0/0/1/0 | 0+0 | 0+0 | 0+0 | 0+0 | 0+0 | 0+0 |
| `01MA81054X90CTYWEAY1F7E2DX` | 750 | 2026-12-19 | n | 1 | 0/1/0 | 0/1/0/0 | 0+0 | 0+0 | 0+0 | 0+0 | 0+0 | 0+0 |
| `01MA82HC0S2PP9M1WGAE6ZN1BA` | 762 | 2026-12-19 | n | 5 | 4/0/1 | 1/1/3/0 | 0+1 | 0+0 | 0+1 | 0+0 | 0+0 | 0+0 |
| `01MA831TV3QYSZNSGHTEYYZH8H` | 774 | 2026-12-19 | n | 2 | 0/0/2 | 0/0/2/0 | 0+0 | 0+0 | 0+0 | 0+0 | 0+0 | 0+0 |
| `01MA83Y0G56MNDQ20PBDZFAK53` | 774 | 2026-12-19 | n | 3 | 0/0/3 | 0/0/3/0 | 0+0 | 0+0 | 0+0 | 0+0 | 0+0 | 0+0 |
| `01MA86475DQJ0G8WRJSCK9JXM5` | 774 | 2026-12-19 | n | 3 | 0/0/3 | 0/1/2/0 | 0+0 | 0+0 | 0+0 | 0+0 | 0+0 | 0+0 |
| `01MA86GFY3E42K3QTM4B5MQNXW` | 796 | 2026-12-19 | n | 3 | 0/1/2 | 0/0/3/0 | 0+0 | 0+0 | 0+0 | 0+0 | 0+0 | 0+0 |
| `01MA87E0143P8HB7ZS6ZM480BE` | 774 | 2026-12-19 | n | 2 | 0/0/2 | 0/0/2/0 | 0+0 | 0+0 | 0+0 | 0+0 | 0+0 | 0+0 |
| `01MA87G57JFBW18JME0QKR06VY` | 796 | 2026-12-19 | n | 4 | 1/1/2 | 1/2/1/0 | 0+1 | 0+0 | 0+1 | 0+0 | 0+0 | 0+0 |
| `01MA87VZTKAJ3NVXHQHP6WY53V` | 796 | 2026-12-19 | n | 3 | 0/1/2 | 0/0/1/2 | 0+0 | 0+0 | 0+0 | 0+0 | 0+0 | 0+0 |
| `01MA886DVCP0DPG4CZS7QDR361` | 774 | 2026-12-19 | n | 1 | 1/0/0 | 0/1/0/0 | 0+0 | 0+0 | 0+0 | 0+0 | 0+0 | 0+0 |
| `01MA89AFFNMESJMASHB7ZY7FGZ` | 774 | 2026-12-19 | Y | 3 | 0/1/2 | 0/1/2/0 | 0+0 | 0+0 | 0+0 | 0+0 | 0+0 | 0+0 |
| `01MA89HK7GQEP07EY4SWECX41X` | 774 | 2026-12-19 | n | 4 | 1/0/3 | 0/2/1/1 | 0+0 | 0+0 | 0+0 | 1+0 | 0+0 | 1+0 |
| `01MA8ASNKPG7NQR1TJCN3D6350` | 240 | 2026-12-19 | n | 5 | 1/1/3 | 0/1/3/1 | 0+0 | 0+0 | 0+0 | 0+0 | 0+0 | 0+0 |
| `01MA8GKSHQWAZN5W9J6XAP1SR5` | 243 | 2026-12-20 | n | 6 | 2/0/4 | 0/2/3/1 | 0+0 | 0+0 | 0+0 | 0+0 | 0+0 | 0+0 |
| `01MA8GN59BVM91WF0HQYBJQYPP` | 241 | 2026-12-20 | n | 6 | 4/0/2 | 0/0/4/2 | 0+0 | 0+0 | 0+0 | 0+0 | 0+0 | 0+0 |
| `01MA8HE3D8P31KPZ3E4ZKKZVB9` | 242 | 2026-12-20 | n | 4 | 1/1/2 | 0/1/2/1 | 0+0 | 0+0 | 0+0 | 0+0 | 0+0 | 0+0 |
| `01MA940D4GVGBMN9MCFAV4Q5MW` | 800 | 2026-12-20 | n | 2 | 1/1/0 | 0/0/2/0 | 0+0 | 0+0 | 0+0 | 0+0 | 0+0 | 0+0 |
| `01MA941GH11YP5V40J7T2ZHX0V` | 243 | 2026-12-20 | n | 7 | 2/0/5 | 0/3/3/1 | 0+0 | 0+0 | 0+0 | 0+0 | 0+0 | 0+0 |
| `01MA94AAYD1JXX6DMCN7XMEJGK` | 762 | 2026-12-20 | n | 5 | 0/1/4 | 0/1/4/0 | 0+0 | 0+0 | 0+0 | 0+0 | 0+0 | 0+0 |
| `01MA94Z0F90DM4N8MZG9DECB9B` | 797 | 2026-12-20 | n | 1 | 1/0/0 | 0/1/0/0 | 0+0 | 0+0 | 0+0 | 0+0 | 0+0 | 0+0 |
| `01MA952C4WADBXGC3JYQXTD3NA` | 802 | 2026-12-20 | n | 4 | 2/0/2 | 0/0/2/2 | 0+0 | 0+0 | 0+0 | 0+0 | 0+0 | 0+0 |
| `01MA95538T2J0QG6TZ4DCTQPKE` | 796 | 2026-12-20 | n | 1 | 0/0/1 | 0/0/1/0 | 0+0 | 0+0 | 0+0 | 0+0 | 0+0 | 0+0 |
| `01MA95BYR26ZMBZJZYHERMWBB8` | 242 | 2026-12-20 | n | 3 | 3/0/0 | 0/1/2/0 | 0+0 | 0+0 | 0+0 | 0+0 | 0+0 | 0+0 |
| `01MA95CDDVDNFYT9GGZQSQGBA8` | 241 | 2026-12-20 | Y | 4 | 0/0/4 | 0/1/3/0 | 0+0 | 0+0 | 0+0 | 0+0 | 0+0 | 0+0 |
| `01MA964SNAW0E8P46PD9NSS2G2` | 240 | 2026-12-20 | n | 6 | 2/2/2 | 0/1/3/2 | 0+0 | 0+0 | 0+0 | 0+0 | 0+0 | 0+0 |
| `01MA967QRKTGGT79YNGDP62X1R` | 798 | 2026-12-20 | n | 6 | 3/1/2 | 0/2/3/1 | 0+0 | 0+0 | 0+0 | 0+0 | 0+0 | 0+0 |
| `01MA96GZQNEYJ9TRB2078DBBF3` | 802 | 2026-12-20 | Y | 1 | 1/0/0 | 0/0/1/0 | 0+0 | 0+0 | 0+0 | 0+0 | 0+0 | 0+0 |
| `01MA98PNZ4Q15TN1HYEFZH5R9F` | 240 | 2026-12-20 | n | 5 | 1/1/3 | 0/1/4/0 | 0+0 | 0+0 | 0+0 | 0+0 | 0+0 | 0+0 |
| `01MA996NMX0E99N8BH89478721` | 802 | 2026-12-20 | n | 2 | 1/1/0 | 0/0/2/0 | 0+0 | 0+0 | 0+0 | 0+0 | 0+0 | 0+0 |
| `01MA9BYS1FHFB8V8XY1WCA0FQ7` | 802 | 2026-12-20 | n | 1 | 0/0/1 | 0/0/1/0 | 0+0 | 0+0 | 0+0 | 0+0 | 0+0 | 0+0 |
| `01MA9DJN82SFYD8T3K4VBBZMK5` | 13 | 2026-12-20 | n | 2 | 0/1/1 | 0/0/0/2 | 0+0 | 0+0 | 0+0 | 0+0 | 0+0 | 0+0 |

Extension cohort per day (per-capture rows in the JSON; 274 captures
with rows of 332):

| Date | Captures | Degraded | Outcome rows | C/R/U | `<40`/`40-54`/`55-69`/`70+` | supp @(70,45) | recv @(70,35) |
|---|---|---|---|---|---|---|---|
| 2026-12-20 | 41 | 4 | 94 | 37/16/41 | 8/36/35/15 | 10 | 2 |
| 2026-12-21 | 45 | 3 | 124 | 38/21/65 | 12/29/61/22 | 4 | 8 |
| 2026-12-22 | 38 | 2 | 100 | 36/18/46 | 3/40/49/8 | 7 | 2 |
| 2026-12-23 | 44 | 2 | 103 | 37/15/51 | 4/37/49/13 | 6 | 3 |
| 2026-12-24 | 4 | 0 | 10 | 4/2/4 | 1/3/5/1 | 0 | 0 |
| 2026-12-25 | 23 | 4 | 44 | 13/8/23 | 4/16/19/5 | 1 | 3 |
| 2026-12-26 | 56 | 19 | 168 | 47/34/87 | 8/62/89/9 | 4 | 3 |
| 2026-12-27 | 23 | 2 | 56 | 14/8/34 | 4/23/24/5 | 6 | 2 |

## Summary of findings

No replacement band pair is proposed from this dataset. The data
supports keeping `(70, 40)` for `confidence_bands` mode:

1. `(70, 40)` sits on the unique zero-flip plateau: every
   action-equivalent pair on the grid has `drop_min = 40` (with any
   `high_min >= 40` — those pairs differ only in severity-cap
   behaviour, which this action-level rescore does not measure).
   Every neighbouring `drop_min` moves real rows: +5 suppresses
   4.2% (primary) / 5.4% (extension) of outcome rows, -5 recovers
   1.8% / 3.3%.
2. This corpus cannot calibrate `high_min`: raising or lowering it
   flips zero persist/drop actions. `high_min` only determines which
   persisted rows are severity-capped, so calibrating it requires
   ground-truth severity labels rather than a capture rescore.

## Limitations

- **Stability, not accuracy.** Captured rows carry no ground truth,
  so this dataset measures decision stability under band changes —
  never precision or recall.
- **Accrual ended 2026-12-27.** The v3.0.0 reset started a fresh
  capture store (schema 1). The 39 post-reset captures are outside
  these cohorts by schema and cannot be joined to pre-reset captures.
- **Small primary cohort.** 167 outcome rows over 69 captures across
  two days (2026-12-19/20); CIs are correspondingly wide (the (70,35)
  recovery CI reaches 0). The extension cohort (699 rows, 8 days)
  carries most of the statistical weight.
- **Unsegmented extension axes.** Days, PR groups, template stamps,
  and budgets were not segmented (unlike the h0 aggregator); the
  21 `gemini-helium` rows are pooled in without splitting. Segmented
  re-runs can use `CADUCEUS_BAND_RESCORE_CAPTURE_DIRS` over any
  capture subset.
- **Degraded runs.** 34 of 401 cohort captures were degraded and are
  included as recorded without per-row degraded-mode relabelling.
- **Single-operator corpus.** All measurements come from a single
  operator's repository corpus and reflect that workload only.

## Reproduction

```bash
# captures must sit operator-local; ":"-separated dirs
CADUCEUS_BAND_RESCORE_CAPTURE_DIRS="<backup-capture-dir>:<capture-dir>" \
  cargo test --locked --test band_rescore_test band_rescore_tool_run -- --ignored --nocapture
```

Pins: `cargo nextest run --locked --all-targets -E 'binary(band_rescore_test)'`.
The report JSON is deterministic (fixed seed, BTreeMap ordering, no
timestamps): re-running over the same captures regenerates it
byte-identically. `inputs.dirs` entries are reduced to their final
path component by the tool itself, so the published JSON is the
tool's native output.

## Code references

- [`src/review/gate.rs`](../../src/review/gate.rs) (`GATE_HIGH_MIN`,
  `GATE_DROP_MIN`, `PRODUCTION_BANDS`, `gate()`)
- [`src/review/engine/capture.rs`](../../src/review/engine/capture.rs)
  (capture record schema)
- [`src/review/engine/mod.rs`](../../src/review/engine/mod.rs)
  (`gate()` call site)
- [`tests/eval/band_rescore.rs`](../../tests/eval/band_rescore.rs)
- [`tests/eval/band_rescore_test.rs`](../../tests/eval/band_rescore_test.rs)
