#!/usr/bin/env python3
"""Historical soak aggregates (read-only).

Reads retained capture JSONs (`run-*.json`) from the dogfood
capture dir and prints the calibration report tables as
markdown. Stdlib only; opens files read-only; prints aggregates
only (no prompts, args, or finding text).

Schema numbers restarted at 1 in v3. A directory containing
schema 1 cannot be attributed to the historical series by version.

Cohorts (never silently pooled):
  PRIMARY   schema >= 8 with finder_lane_loop_stats rows
  CONTRAST  schema 4..7, excluded from PRIMARY
  Literal AC cohort = schema >= 4 with stats rows.

Tier span: bucket_token_wall echoes budgets.max_tokens
(mod.rs), so under the Recommended preset the wall value IS
the bucket: B0 2_200_000 (micro, the old "Small"), B1
3_100_000 (standard, old "Medium"), B2 4_000_000, B3
5_300_000 (loop.rs BUCKET_* since the re-rate,
2026-12-19). Pre-re-rate captures carry the old walls
(1_300_000 / 1_800_000 / 2_600_000 / 3_400_000) and classify
to the same buckets via the legacy map entries. Off-grid
walls (Frugal-scaled) or 0 (uncapped) are labelled as such;
the host-side preset stamp confirms presets.

Usage: soak_581_aggregates.py [CAPTURE_DIR]
Default dir: $CADUCEUS_CAPTURE_DIR or
~/.local/state/caduceus-dogfood/capture
"""

from __future__ import annotations

import collections
import glob
import json
import os
import sys
from collections.abc import Mapping, Sequence
from typing import Any

DEFAULT_CAPTURE_DIR = "~/.local/state/caduceus-dogfood/capture"

BUCKET_BY_WALL = {
    2_200_000: "B0 micro (old Small)",
    3_100_000: "B1 standard (old Medium)",
    4_000_000: "B2 large",
    5_300_000: "B3 heavy",
    # Pre-re-rate walls (retained captures; same buckets).
    1_300_000: "B0 micro (old Small)",
    1_800_000: "B1 standard (old Medium)",
    2_600_000: "B2 large",
    3_400_000: "B3 heavy",
}

B0_WALL = 2_200_000
B1_WALL = 3_100_000
LEGACY_B0_WALL = 1_300_000
LEGACY_B1_WALL = 1_800_000


def bucket_label(wall: Any) -> str:
    if wall in BUCKET_BY_WALL:
        return BUCKET_BY_WALL[wall]
    if wall == 0:
        return "uncapped (0)"
    return f"off-grid {wall} (preset-scaled?)"


def resolve_capture_dir(argv: Sequence[str], env: Mapping[str, str]) -> str:
    """Capture dir precedence: argv[1] > $CADUCEUS_CAPTURE_DIR > default."""
    if len(argv) > 1:
        return argv[1]
    return env.get("CADUCEUS_CAPTURE_DIR", os.path.expanduser(DEFAULT_CAPTURE_DIR))


def load(capture_dir: str) -> tuple[list[str], list[dict[str, Any]], int]:
    files = sorted(glob.glob(os.path.join(capture_dir, "run-*.json")))
    rows: list[dict[str, Any]] = []
    unparseable = 0
    for path in files:
        try:
            with open(path, encoding="utf-8") as fh:
                rows.append(json.load(fh))
        except Exception:
            unparseable += 1
    return files, rows, unparseable


def stats_of(rec: Mapping[str, Any]) -> list[dict[str, Any]]:
    stats = rec.get("finder_lane_loop_stats")
    return stats if isinstance(stats, list) else []


def schema_of(rec: Mapping[str, Any]) -> int | None:
    v = rec.get("capture_schema_version")
    return v if isinstance(v, int) else None


def select_cohorts(
    rows: Sequence[Mapping[str, Any]],
) -> tuple[list[Mapping[str, Any]], list[Mapping[str, Any]]]:
    """Return (PRIMARY, literal-AC) cohorts; eras are never pooled.

    PRIMARY: schema >= 8 with lane stats. Literal AC: schema >= 4
    with lane stats. A capture with no stats rows is not substantive
    in either cohort (absent != zero).
    """
    primary = [r for r in rows if (schema_of(r) or 0) >= 8 and stats_of(r)]
    literal = [r for r in rows if (schema_of(r) or 0) >= 4 and stats_of(r)]
    return primary, literal


def aggregate_primary(
    primary: Sequence[Mapping[str, Any]],
) -> dict[str, Any]:
    """Derived PRIMARY report figures over all lane rows of the cohort."""
    lanes = [row for r in primary for row in stats_of(r)]

    nudge = collections.Counter(r.get("stall_nudge_outcome") for r in lanes)
    fired = sum(1 for r in lanes if r.get("stall_nudge_fired"))
    complied = nudge.get("complied_new_evidence", 0)
    repeated = nudge.get("repeated_again", 0)

    excuses = sum(r.get("diet_excuses_taken") or 0 for r in lanes)
    repeat_events = sum(r.get("repeat_events_total") or 0 for r in lanes)

    np_lanes = [
        r
        for r in lanes
        if str(r.get("break_reason", "")).startswith("no_progress")
    ]
    fin_tokens = sum(r.get("final_pass_completion_tokens") or 0 for r in np_lanes)
    fin_base = sum(r.get("finder_tokens") or 0 for r in np_lanes)

    strikes = collections.Counter(r.get("strikes_earned_total") for r in np_lanes)
    occ = [r.get("max_pair_occurrences") or 0 for r in lanes]

    return {
        "lanes": lanes,
        "breaks": collections.Counter(r.get("break_reason") for r in lanes),
        "first_repeat": collections.Counter(
            r.get("first_repeat_round")
            for r in lanes
            if r.get("first_repeat_round") is not None
        ),
        "nudge": nudge,
        "nudge_fired": fired,
        "nudge_complied": complied,
        "nudge_repeated": repeated,
        "excuses": excuses,
        "repeat_events": repeat_events,
        "np_lanes": np_lanes,
        "fin_tokens": fin_tokens,
        "fin_base": fin_base,
        "strikes": strikes,
        "near_cap": sum(1 for o in occ if o >= 3),
        "lane_count": len(lanes),
    }


def main(argv: Sequence[str] | None = None, env: Mapping[str, str] | None = None) -> None:
    argv = list(sys.argv) if argv is None else list(argv)
    env = os.environ if env is None else env
    capture_dir = resolve_capture_dir(argv, env)
    files, rows, unparseable = load(capture_dir)
    by_schema = collections.Counter(schema_of(r) for r in rows)
    if 1 in by_schema:
        raise SystemExit(
            "Refusing schema 1 in a historical soak report. "
            "Use a separate directory for v3 captures and tests/eval/run_eval.py to adapt them."
        )
    print("# Historical soak aggregates")
    print(f"capture_dir: {capture_dir}")
    print(f"files: {len(files)}  unparseable: {unparseable}")

    print("\n## Census by capture_schema_version")
    print("| schema | captures | with lane stats | started_at range |")
    print("|---|---|---|---|")
    for s in sorted(by_schema, key=lambda x: (x is None, x)):
        cohort = [r for r in rows if schema_of(r) == s]
        n_stats = sum(1 for r in cohort if stats_of(r))
        starts = sorted(r.get("started_at") for r in cohort if r.get("started_at"))
        span = f"{starts[0]} .. {starts[-1]}" if starts else "-"
        print(f"| {s} | {len(cohort)} | {n_stats} | {span} |")

    primary, literal = select_cohorts(rows)
    print("\n## Trigger check (#581 AC1: >=30 substantive, Small+Medium span)")
    print(f"- literal AC cohort (schema>=4 with stats): {len(literal)}")
    print(f"- PRIMARY historical cohort (schema>=8 with stats): {len(primary)}")
    wall_counts = collections.Counter(r.get("bucket_token_wall") for r in primary)
    print("- PRIMARY bucket (wall) span:")
    for wall, n in sorted(wall_counts.items(), key=lambda kv: str(kv[0])):
        print(f"  - {bucket_label(wall)}: {n}")
    b0_n = wall_counts.get(B0_WALL, 0) + wall_counts.get(LEGACY_B0_WALL, 0)
    b1_n = wall_counts.get(B1_WALL, 0) + wall_counts.get(LEGACY_B1_WALL, 0)
    has_b0 = b0_n > 0
    has_b1 = b1_n > 0
    print(
        f"- tier span (B0+B1 present): {has_b0 and has_b1} "
        f"(B0={b0_n}, B1={b1_n})"
    )

    agg = aggregate_primary(primary)
    lanes = agg["lanes"]
    print(f"\n## PRIMARY report ({len(primary)} captures, {len(lanes)} lanes)")
    if not lanes:
        print("(no lanes)")
        return

    print("\n### Break-reason mix (lanes)")
    for reason, n in agg["breaks"].most_common():
        print(f"- {reason}: {n} ({n / len(lanes):.1%})")

    print("\n### first_repeat_round distribution (lanes with a repeat)")
    for rnd, n in sorted(agg["first_repeat"].items()):
        print(f"- round {rnd}: {n}")

    print("\n### Stall nudge")
    print(f"- fired: {agg['nudge_fired']}/{len(lanes)}")
    for outcome, n in agg["nudge"].most_common():
        print(f"- {outcome}: {n}")
    complied = agg["nudge_complied"]
    repeated = agg["nudge_repeated"]
    if complied + repeated:
        print(
            f"- compliance (complied/(complied+repeated_again)): "
            f"{complied}/{complied + repeated} = "
            f"{complied / (complied + repeated):.1%}"
        )

    excuses = agg["excuses"]
    repeat_events = agg["repeat_events"]
    denom = excuses + repeat_events
    print("\n### Diet-excuse rate (scoping-derived definition)")
    print(f"- diet_excuses_taken total: {excuses}")
    print(f"- repeat_events_total total: {repeat_events}")
    print(
        f"- excuse rate: {excuses}/{denom} = {excuses / denom:.1%}"
        if denom
        else "- excuse rate: n/a"
    )

    np_lanes = agg["np_lanes"]
    fin_tokens = agg["fin_tokens"]
    fin_base = agg["fin_base"]
    print("\n### Final-pass cost on no-progress breaks")
    print(f"- no-progress lanes: {len(np_lanes)}")
    print(f"- final_pass_completion_tokens sum: {fin_tokens}")
    print(
        f"- share of those lanes' finder_tokens: "
        f"{fin_tokens}/{fin_base} = {fin_tokens / fin_base:.1%}"
        if fin_base
        else "- share: n/a"
    )

    print("\n### Threshold inputs (strike limit 2 / occurrence cap 4)")
    print(
        f"- strikes_earned_total on no-progress lanes: "
        f"{dict(sorted(agg['strikes'].items(), key=lambda kv: str(kv[0])))}"
    )
    print(
        f"- max_pair_occurrences >=3 lanes: {agg['near_cap']}/{len(lanes)} "
        f"(occurrence cap = 4)"
    )


if __name__ == "__main__":
    main()
