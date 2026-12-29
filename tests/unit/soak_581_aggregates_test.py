"""Fixture pins for historical soak aggregates.

Synthetic capture JSON only — no live daemon data. Pins cohort
selection (PRIMARY schema >= 8, literal AC schema >= 4, eras never
pooled), the derived rates (nudge compliance, diet-excuse rate,
final-pass share), bucket labelling, and capture-dir resolution on
the definitions ported from the store skeleton.
"""

from __future__ import annotations

import json
from pathlib import Path
from typing import Any

import pytest

from tests.unit.soak_581_aggregates import (
    B0_WALL,
    B1_WALL,
    aggregate_primary,
    bucket_label,
    load,
    main,
    resolve_capture_dir,
    schema_of,
    select_cohorts,
    stats_of,
)


def _lane(**over: Any) -> dict[str, Any]:
    row: dict[str, Any] = {
        "break_reason": "clean",
        "first_repeat_round": None,
        "stall_nudge_fired": False,
        "stall_nudge_outcome": None,
        "diet_excuses_taken": 0,
        "repeat_events_total": 0,
        "final_pass_completion_tokens": None,
        "finder_tokens": 0,
        "strikes_earned_total": 0,
        "max_pair_occurrences": 0,
    }
    row.update(over)
    return row


def _capture(schema: Any, lanes: list[dict[str, Any]], **over: Any) -> dict[str, Any]:
    rec: dict[str, Any] = {
        "started_at": "2026-12-18T00:00:00Z",
        "bucket_token_wall": B0_WALL,
        "finder_lane_loop_stats": lanes,
    }
    if schema is not None:
        rec["capture_schema_version"] = schema
    rec.update(over)
    return rec


def _rows() -> list[dict[str, Any]]:
    return [
        # Pre-v4 era with stats: neither cohort (contrast/absent era).
        _capture(3, [_lane()]),
        # Literal-AC only (schema 4..7 never enter PRIMARY).
        _capture(4, [_lane()]),
        # Empty stats == not substantive, even in a PRIMARY schema.
        _capture(7, []),
        _capture(
            8,
            [
                _lane(
                    first_repeat_round=2,
                    stall_nudge_fired=True,
                    stall_nudge_outcome="complied_new_evidence",
                    diet_excuses_taken=3,
                    repeat_events_total=1,
                    finder_tokens=50,
                    max_pair_occurrences=3,
                ),
                _lane(
                    break_reason="no_progress_strikes",
                    first_repeat_round=2,
                    stall_nudge_fired=True,
                    stall_nudge_outcome="repeated_again",
                    diet_excuses_taken=1,
                    repeat_events_total=3,
                    final_pass_completion_tokens=10,
                    finder_tokens=100,
                    strikes_earned_total=2,
                    max_pair_occurrences=1,
                ),
            ],
        ),
        _capture(
            9,
            [
                _lane(
                    stall_nudge_outcome="findings_emitted",
                    finder_tokens=50,
                    max_pair_occurrences=5,
                ),
                _lane(
                    break_reason="no_progress_deadline",
                    stall_nudge_fired=True,
                    stall_nudge_outcome="complied_new_evidence",
                    diet_excuses_taken=2,
                    repeat_events_total=2,
                    final_pass_completion_tokens=30,
                    finder_tokens=300,
                    strikes_earned_total=2,
                    max_pair_occurrences=4,
                ),
            ],
            bucket_token_wall=B1_WALL,
        ),
        # No schema version: excluded from both cohorts.
        _capture(None, [_lane()]),
    ]


def _write_capture_dir(tmp_path: Path) -> Path:
    capture_dir = tmp_path / "capture"
    capture_dir.mkdir()
    for i, rec in enumerate(_rows()):
        (capture_dir / f"run-{i:02d}.json").write_text(
            json.dumps(rec), encoding="utf-8"
        )
    (capture_dir / "run-bad.json").write_text("{not json", encoding="utf-8")
    (capture_dir / "other.json").write_text("{}", encoding="utf-8")
    return capture_dir


# ---------------------------------------------------------------------------
# Cohort selection
# ---------------------------------------------------------------------------


def test_cohorts_split_by_schema_and_stats_presence() -> None:
    primary, literal = select_cohorts(_rows())
    assert [schema_of(r) for r in primary] == [8, 9]
    assert [schema_of(r) for r in literal] == [4, 8, 9]


def test_empty_stats_is_not_substantive() -> None:
    rows = [_capture(9, []), _capture(9, [_lane()])]
    primary, literal = select_cohorts(rows)
    assert len(primary) == 1
    assert len(literal) == 1
    assert stats_of(rows[0]) == []


def test_non_int_schema_is_excluded() -> None:
    rows = [_capture("8", [_lane()]), _capture(8, [_lane()])]
    primary, _literal = select_cohorts(rows)
    assert [schema_of(r) for r in primary] == [8]


# ---------------------------------------------------------------------------
# Derived rates on PRIMARY
# ---------------------------------------------------------------------------


def test_primary_derived_rates() -> None:
    primary, _literal = select_cohorts(_rows())
    agg = aggregate_primary(primary)

    assert agg["lane_count"] == 4
    assert agg["breaks"] == {
        "clean": 2,
        "no_progress_strikes": 1,
        "no_progress_deadline": 1,
    }
    assert agg["first_repeat"] == {2: 2}

    # Compliance = complied / (complied + repeated_again) = 2/3.
    assert agg["nudge_fired"] == 3
    assert agg["nudge_complied"] == 2
    assert agg["nudge_repeated"] == 1

    # Excuse rate = excuses / (excuses + repeat_events) = 6/12.
    assert agg["excuses"] == 6
    assert agg["repeat_events"] == 6

    # Final-pass share covers no-progress lanes only: 40/400.
    assert len(agg["np_lanes"]) == 2
    assert agg["fin_tokens"] == 40
    assert agg["fin_base"] == 400

    # Threshold inputs: both broken lanes at exactly the strike limit;
    # three lanes at/past occurrence proximity (>= 3 of cap 4).
    assert agg["strikes"] == {2: 2}
    assert agg["near_cap"] == 3


def test_primary_tier_span_needs_b0_and_b1_walls() -> None:
    primary, _literal = select_cohorts(_rows())
    walls = {r.get("bucket_token_wall") for r in primary}
    assert B0_WALL in walls
    assert B1_WALL in walls
    assert bucket_label(B0_WALL) == "B0 micro (old Small)"
    assert bucket_label(B1_WALL) == "B1 standard (old Medium)"


def test_bucket_label_off_grid_and_uncapped() -> None:
    assert bucket_label(2_200_000) == "B0 micro (old Small)"
    assert bucket_label(3_100_000) == "B1 standard (old Medium)"
    assert bucket_label(4_000_000) == "B2 large"
    assert bucket_label(5_300_000) == "B3 heavy"
    # Pre-re-rate walls classify to the same buckets.
    assert bucket_label(1_300_000) == "B0 micro (old Small)"
    assert bucket_label(1_800_000) == "B1 standard (old Medium)"
    assert bucket_label(2_600_000) == "B2 large"
    assert bucket_label(3_400_000) == "B3 heavy"
    assert bucket_label(0) == "uncapped (0)"
    assert bucket_label(999) == "off-grid 999 (preset-scaled?)"
    assert bucket_label(None) == "off-grid None (preset-scaled?)"


# ---------------------------------------------------------------------------
# Loading and capture-dir resolution
# ---------------------------------------------------------------------------


def test_load_counts_unparseable_and_ignores_non_run_files(
    tmp_path: Path,
) -> None:
    files, rows, unparseable = load(str(_write_capture_dir(tmp_path)))
    assert unparseable == 1
    assert len(rows) == 6
    assert [Path(f).name for f in files] == sorted(Path(f).name for f in files)
    assert all(Path(f).name.startswith("run-") for f in files)


def test_resolve_capture_dir_precedence() -> None:
    env = {"CADUCEUS_CAPTURE_DIR": "/from-env"}
    assert resolve_capture_dir(["prog", "/from-argv"], env) == "/from-argv"
    assert resolve_capture_dir(["prog"], env) == "/from-env"
    default = resolve_capture_dir(["prog"], {})
    assert default.endswith(".local/state/caduceus-dogfood/capture")


# ---------------------------------------------------------------------------
# End-to-end print smoke
# ---------------------------------------------------------------------------


def test_main_prints_census_trigger_and_primary_tables(
    tmp_path: Path, capsys: Any
) -> None:
    capture_dir = _write_capture_dir(tmp_path)
    main(argv=["prog", str(capture_dir)], env={})
    out = capsys.readouterr().out

    assert "# Historical soak aggregates" in out
    assert "## Census by capture_schema_version" in out
    assert "| 8 | 1 | 1 |" in out
    assert "| 7 | 1 | 0 |" in out
    assert "- literal AC cohort (schema>=4 with stats): 3" in out
    assert "- PRIMARY historical cohort (schema>=8 with stats): 2" in out
    assert "- tier span (B0+B1 present): True (B0=1, B1=1)" in out
    assert "- clean: 2 (50.0%)" in out
    assert "compliance (complied/(complied+repeated_again)): 2/3 = 66.7%" in out
    assert "- excuse rate: 6/12 = 50.0%" in out
    assert "share of those lanes' finder_tokens: 40/400 = 10.0%" in out
    assert "max_pair_occurrences >=3 lanes: 3/4" in out


@pytest.mark.parametrize("mixed", [False, True], ids=["schema-1-only", "mixed"])
def test_schema_one_refused_before_historical_report(
    tmp_path: Path, capsys: Any, mixed: bool
) -> None:
    capture_dir = _write_capture_dir(tmp_path) if mixed else tmp_path
    current = _capture(1, [_lane()], pull_request=613)
    (capture_dir / "run-current.json").write_text(json.dumps(current), encoding="utf-8")

    with pytest.raises(SystemExit, match="schema 1.*historical"):
        main(argv=["prog", str(capture_dir)], env={})
    assert capsys.readouterr().out == ""


def test_main_on_empty_dir_reports_no_lanes(tmp_path: Path, capsys: Any) -> None:
    main(argv=["prog", str(tmp_path)], env={})
    out = capsys.readouterr().out
    assert "files: 0  unparseable: 0" in out
    assert "(no lanes)" in out
