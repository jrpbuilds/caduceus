"""Fixture pins for the B4 L2 lab-soak aggregator.

Synthetic JSONL rows + capture records only — no live runs, no
spend. Pins cohort/schema handling, per-arm defect aggregates
(Wilson miss CIs), paired deltas, nudge-compliance
reconstruction boundaries, capture joins (run_id > unique
signature; ambiguous never joins), billed-equivalent leg
weighting with incomplete fallback, and the J-B criteria
readouts as labelled provisional.
"""

from __future__ import annotations

import json

import pytest

from tests.unit.soak_l2_aggregates import (
    ARM_CONTROL,
    ARM_NUDGE,
    aggregate,
    billed_equivalent,
    defect_aggregates,
    evaluate_criteria,
    join_captures,
    load_captures,
    load_jsonl,
    main,
    nudge_compliance,
    paired_delta,
    scored_rows,
    spend_aggregates,
    wilson,
)


def _defect(path: str, *, found: bool = True, tercile: str = "low", kind: str = "low_churn_prod", severity_miss: bool = False) -> dict:
    return {
        "path": path,
        "kind": kind,
        "tercile": tercile,
        "rank": 40,
        "expected_severity": "blocking",
        "found": found,
        "severity_miss": severity_miss,
    }


def _lane(rounds: int = 10, examined: int = 0, break_reason: str = "clean") -> dict:
    return {
        "lane": "core/correctness",
        "rounds_run": rounds,
        "examined_priority_count": examined,
        "paths_read_distinct": examined,
        "break_reason": break_reason,
    }


def _row(
    *,
    arm: str = ARM_CONTROL,
    case_id: str = "case-a",
    repeat: int = 0,
    defects: list[dict] | None = None,
    lanes: list[dict] | None = None,
    total_tokens: int = 1000,
    nudge_fired: bool = False,
    nudge_round: int | None = None,
    max_rounds: int = 40,
    sampled: bool = False,
    findings: int = 1,
    error: str | None = None,
    changed_files: int = 50,
    total_churn: int = 500,
    run_id: str | None = None,
    zone: str = "A",
) -> dict:
    defects = defects if defects is not None else []
    row = {
        "schema": "l2-lab-soak-run/1",
        "case_id": case_id,
        "zone": zone,
        "shape_id": "SYN-L2-A0",
        "arm": arm,
        "repeat": repeat,
        "model": "deepseek-flash-latest",
        "verifier_model": "claude-haiku-5.5",
        "budgets": {"max_rounds": max_rounds, "max_calls": 160, "max_tokens": 2200000},
        "capture": {
            "changed_files": changed_files,
            "reviewable_files": changed_files,
            "total_churn": total_churn,
            "priority_set_size": changed_files,
            "sampled": sampled,
        },
        "tokens": {
            "prompt_tokens": total_tokens - 100,
            "completion_tokens": 100,
            "total_tokens": total_tokens,
        },
        "ms": 1000,
        "findings": findings,
        "defects_found": sum(1 for d in defects if d["found"]),
        "severity_misses": sum(1 for d in defects if d["severity_miss"]),
        "defects": defects,
        "lanes": lanes if lanes is not None else [_lane()],
        "nudge_fired": nudge_fired,
        "nudge_round": nudge_round,
        "error": error,
    }
    if run_id is not None:
        row["run_id"] = run_id
    return row


def _capture(run_id: str, *, rounds: int = 10, examined: int = 0, finder_usage=None, verifier_usage=None) -> dict:
    return {
        "run_id": run_id,
        "capture_schema_version": 12,
        "changed_files": 50,
        "total_churn": 500,
        "sampled": False,
        "finder_usage_responses": finder_usage if finder_usage is not None else [],
        "verifier_usage_responses": verifier_usage if verifier_usage is not None else [],
        "finder_lane_loop_stats": [
            {"lane": "core/correctness", "rounds_run": rounds, "examined_priority_count": examined}
        ],
    }


def test_load_jsonl_schema_and_parse_handling(tmp_path):
    good = _row()
    off = dict(good, schema="other/9")
    path = tmp_path / "runs.jsonl"
    path.write_text(
        json.dumps(good) + "\n" + json.dumps(off) + "\nnot json\n\n",
        encoding="utf-8",
    )
    rows, unparseable, off_schema = load_jsonl([str(path)])
    assert len(rows) == 1
    assert unparseable == 1
    assert off_schema == 1


def test_error_rows_excluded_from_denominators():
    rows = [
        _row(defects=[_defect("src/a.rs")]),
        _row(error="boom", defects=[_defect("src/a.rs", found=False)]),
    ]
    scored = scored_rows(rows)
    assert len(scored) == 1
    agg = defect_aggregates(scored)
    assert agg[ARM_CONTROL]["pooled"]["total"] == 1
    assert agg[ARM_CONTROL]["pooled"]["found"] == 1


def test_defect_aggregates_wilson_miss_ci():
    # 8/10 found -> miss 0.2; Wilson miss CI approx [0.057, 0.510].
    defects = [_defect(f"src/f{i}.rs", found=(i < 8)) for i in range(10)]
    agg = defect_aggregates([_row(defects=defects)])
    pooled = agg[ARM_CONTROL]["pooled"]
    assert pooled["total"] == 10
    assert pooled["found"] == 8
    assert pooled["missed"] == 2
    assert pooled["miss_rate"] == pytest.approx(0.2)
    lo, hi = pooled["miss_ci95"]
    assert lo == pytest.approx(0.057, abs=0.01)
    assert hi == pytest.approx(0.510, abs=0.01)
    # Wilson helper sanity: empty cohort is the full interval.
    assert wilson(0, 0) == (0.0, 1.0)


def test_paired_delta_counts_and_low_tercile_subset():
    a_defects = [
        _defect("src/a.rs"),                      # both found
        _defect("src/b.rs", found=False),         # only C finds
        _defect("src/c.rs"),                      # only A finds
        _defect("src/d.rs", found=False),         # neither
        _defect("src/e.rs", tercile="high"),      # both, high tercile
    ]
    c_defects = [
        _defect("src/a.rs"),
        _defect("src/b.rs"),
        _defect("src/c.rs", found=False),
        _defect("src/d.rs", found=False),
        _defect("src/e.rs", tercile="high"),
    ]
    rows = [
        _row(arm=ARM_CONTROL, defects=a_defects),
        _row(arm=ARM_NUDGE, defects=c_defects, nudge_fired=True, nudge_round=30),
    ]
    paired = paired_delta(rows)
    assert paired["all"] == {
        "pairs": 5,
        "both_found": 2,
        "only_a": 1,
        "only_b": 1,
        "neither": 1,
    }
    assert paired["low_tercile"]["pairs"] == 4
    assert paired["unpaired_a"] == 0
    assert paired["unpaired_b"] == 0


def test_nudge_compliance_reconstruction_boundaries():
    # max_rounds=40 -> earliest-eligibility threshold ceil(0.75*40)=30.
    rows = [
        _row(
            arm=ARM_NUDGE,
            nudge_fired=True,
            nudge_round=90,
            lanes=[
                _lane(rounds=30, examined=0),   # eligible, not compliant
                _lane(rounds=35, examined=2),   # eligible, compliant (proxy)
                _lane(rounds=29, examined=5),   # below threshold: ineligible
            ],
        ),
        _row(arm=ARM_NUDGE, nudge_fired=False, lanes=[_lane(rounds=39, examined=9)]),
        _row(arm=ARM_CONTROL, nudge_fired=True, lanes=[_lane(rounds=39, examined=9)]),
    ]
    comp = nudge_compliance(rows)
    assert comp["fired_runs"] == 1
    assert comp["eligible_lanes"] == 2
    assert comp["compliant_proxy_lanes"] == 1
    assert comp["compliance_proxy_rate"] == pytest.approx(0.5)
    assert "proxy" in comp["method"]


def test_capture_join_run_id_signature_and_ambiguity():
    row_runid = _row(run_id="run-1")
    row_sig = _row()  # signature: F=50 churn=500 lanes rounds10/examined0
    row_amb = _row(changed_files=50)  # same signature as row_sig captures below
    captures = {
        "run-1": _capture("run-1"),
        "run-2": _capture("run-2"),
        "run-3": _capture("run-3"),
    }
    rows = [row_runid, row_sig, dict(row_amb)]
    counts = join_captures(rows, captures)
    # run_id joins directly; the two identical signatures are
    # ambiguous across run-2/run-3 -> never joined.
    assert counts["run_id"] == 1
    assert counts["signature"] == 0
    assert counts["ambiguous"] == 2
    assert rows[0].get("join_method") == "run_id"
    assert "capture_rec" not in rows[1]


def test_capture_join_unique_signature():
    row = _row()
    captures = {"only": _capture("only")}
    counts = join_captures([row], captures)
    assert counts["signature"] == 1
    assert row.get("join_method") == "signature"


def test_capture_join_two_rows_one_capture_is_ambiguous():
    # Two rows competing for one signature capture: neither
    # joins (attaching both would double-count its spend).
    rows = [_row(), _row()]
    counts = join_captures(rows, {"only": _capture("only")})
    assert counts["signature"] == 0
    assert counts["ambiguous"] == 2
    assert all("capture_rec" not in r for r in rows)


def test_capture_join_unhashable_signature_components_never_crash():
    # Hostile/hand-made JSON can put a list where the producer
    # emits a count; the signature reads as absent, not a crash.
    hostile = _capture("only")
    hostile["changed_files"] = []
    row = _row()
    counts = join_captures([row], {"only": hostile})
    assert counts["signature"] == 0
    assert counts["unmatched"] == 1
    assert "capture_rec" not in row


def test_load_captures_counts_non_object_and_missing_run_id(tmp_path):
    (tmp_path / "run-list.json").write_text("[]")
    (tmp_path / "run-scalar.json").write_text('"text"')
    (tmp_path / "run-noid.json").write_text(json.dumps({"capture_schema_version": 12}))
    (tmp_path / "run-good.json").write_text(json.dumps(_capture("run-good")))
    by_id, unparseable = load_captures(str(tmp_path))
    assert set(by_id) == {"run-good"}
    assert unparseable == 3


def test_billed_equivalent_missing_write_and_reasoning_is_incomplete():
    # Three reported legs that do not reconcile with the total
    # are not "complete": missing legs must not zero-fill into a
    # weighted total claimed complete.
    usage = {
        "prompt_tokens": 1000,
        "completion_tokens": 100,
        "total_tokens": 1100,
        "input_uncached": 200,
        "cache_read": 800,
        "output_visible": 80,
    }
    cap = _capture("r", finder_usage=[usage])
    billed, incomplete_n, n = billed_equivalent(cap)
    assert billed == pytest.approx(1100.0)
    assert incomplete_n == 1
    assert n == 1


def test_criterion_3_empty_cohort_does_not_pass():
    crit = aggregate([])["criteria"]["criterion_3_thrash"]
    assert crit["clean_share_delta_pp_vs_a"] is None
    assert crit["median_spend_ratio_c_over_a"] is None
    assert crit["pass"] is False


def test_billed_equivalent_legs_and_incomplete_fallback():
    finder = {
        "prompt_tokens": 1000,
        "completion_tokens": 100,
        "total_tokens": 1100,
        "input_uncached": 200,
        "cache_read": 800,
        "cache_write": 0,
        "output_visible": 80,
        "reasoning": 20,
    }
    verifier = {
        "prompt_tokens": 500,
        "completion_tokens": 50,
        "total_tokens": 550,
        "input_uncached": 100,
        "cache_read": 400,
        "cache_write": 0,
        "output_visible": 40,
        "reasoning": 10,
    }
    incomplete = {"prompt_tokens": 700, "completion_tokens": 70, "total_tokens": 770}
    cap = _capture(
        "r",
        finder_usage=[finder, incomplete],
        verifier_usage=[verifier],
    )
    billed, incomplete_n, n = billed_equivalent(cap)
    # finder complete: 200 + 0.02*800 + 4*100 = 616
    # verifier complete: 100 + 0.1*400 + 5*50 = 390
    # incomplete finder row: counted fallback 770
    assert billed == pytest.approx(616 + 390 + 770)
    assert incomplete_n == 1
    assert n == 3


def test_spend_aggregates_and_billed_when_joined():
    finder = {
        "prompt_tokens": 1000,
        "completion_tokens": 100,
        "total_tokens": 1100,
        "input_uncached": 200,
        "cache_read": 800,
        "cache_write": 0,
        "output_visible": 80,
        "reasoning": 20,
    }
    row = _row(run_id="run-1", total_tokens=1100)
    join_captures([row], {"run-1": _capture("run-1", finder_usage=[finder])})
    spend = spend_aggregates([row])
    entry = spend[ARM_CONTROL]
    assert entry["counted_total_median"] == 1100
    assert entry["billed_equiv_median"] == pytest.approx(616.0)
    assert entry["clean_lane_share"] == pytest.approx(1.0)


def test_criteria_evaluation_perfect_and_failing_cohorts():
    low_defects = [_defect(f"src/l{i}.rs") for i in range(20)]
    lanes = [_lane(rounds=35, examined=3)]
    perfect = [
        _row(arm=ARM_CONTROL, defects=low_defects),
        _row(
            arm=ARM_NUDGE,
            defects=low_defects,
            lanes=lanes,
            nudge_fired=True,
            nudge_round=90,
        ),
    ]
    summary = aggregate(perfect)
    crit = summary["criteria"]
    assert crit["criterion_1_low_tercile_miss"]["pass"] is True
    assert crit["criterion_2_nudge_compliance_proxy"]["pass"] is True
    assert crit["criterion_3_thrash"]["pass"] is True
    assert crit["criterion_4_honesty"]["pass"] is True
    assert "provisional" in crit["label"]

    failing = [
        _row(
            arm=ARM_CONTROL,
            defects=[_defect(f"src/l{i}.rs", found=False) for i in range(20)],
        ),
        _row(
            arm=ARM_NUDGE,
            defects=[_defect(f"src/l{i}.rs", found=False) for i in range(20)],
            lanes=[_lane(rounds=35, examined=0)],
            nudge_fired=True,
            nudge_round=90,
            sampled=True,
            findings=0,
        ),
    ]
    crit2 = evaluate_criteria(
        failing,
        defect_aggregates(failing),
        paired_delta(failing),
        nudge_compliance(failing),
        spend_aggregates(failing),
    )
    assert crit2["criterion_1_low_tercile_miss"]["pass"] is False
    assert crit2["criterion_2_nudge_compliance_proxy"]["pass"] is False
    assert crit2["criterion_4_honesty"]["pass"] is False


def test_render_has_no_python_none_literals():
    # Footer-quality standard: rendered markdown must never
    # leak Python None/dict reprs into operator-facing tables.
    rows = [
        _row(arm=ARM_CONTROL, defects=[_defect("src/a.rs")]),
        _row(
            arm=ARM_NUDGE,
            defects=[_defect("src/a.rs", found=False)],
            nudge_fired=True,
            nudge_round=30,
            lanes=[_lane(rounds=35, examined=1)],
        ),
    ]
    from tests.unit.soak_l2_aggregates import render_markdown

    rendered = render_markdown(aggregate(rows))
    assert "None" not in rendered
    assert "{'" not in rendered
    assert "| - | - |" in rendered  # unjoined billed columns render "-"


def test_main_smoke_markdown(tmp_path, capsys):
    path = tmp_path / "runs.jsonl"
    rows = [
        _row(arm=ARM_CONTROL, defects=[_defect("src/a.rs")]),
        _row(arm=ARM_NUDGE, defects=[_defect("src/a.rs")], nudge_fired=True, nudge_round=5),
    ]
    path.write_text("\n".join(json.dumps(r) for r in rows) + "\n", encoding="utf-8")
    main([str(path)], env={})
    out = capsys.readouterr().out
    assert "# L2 lab soak aggregates (B4)" in out
    assert ARM_NUDGE in out
    assert "provisional" in out


def test_maya_zone_divergence_not_pooled():
    # B5 Leg-3 divergence case: Zone A compliant (1/1), Zone B
    # examined=0 (0/1). Pooled rate is 0.500 — pooling must not
    # let Zone B hide inside it (B6 plan §6 freeze).
    rows = [
        _row(
            arm=ARM_NUDGE,
            zone="A",
            nudge_fired=True,
            nudge_round=90,
            lanes=[_lane(rounds=35, examined=3)],
            defects=[_defect("src/a.rs")],
        ),
        _row(
            arm=ARM_NUDGE,
            zone="B",
            nudge_fired=True,
            nudge_round=95,
            lanes=[_lane(rounds=35, examined=0)],
            defects=[_defect("src/b.rs", found=False)],
        ),
    ]
    comp = nudge_compliance(rows)
    assert comp["fired_runs"] == 2
    assert comp["eligible_lanes"] == 2
    assert comp["compliant_proxy_lanes"] == 1
    assert comp["compliance_proxy_rate"] == pytest.approx(0.5)
    assert comp["by_zone"]["A"]["compliance_proxy_rate"] == pytest.approx(1.0)
    assert comp["by_zone"]["B"]["compliance_proxy_rate"] == pytest.approx(0.0)
    crit = evaluate_criteria(
        rows,
        defect_aggregates(rows),
        paired_delta(rows),
        comp,
        spend_aggregates(rows),
    )["criterion_2_nudge_compliance_proxy"]
    assert crit["by_zone_rates"] == {"A": pytest.approx(1.0), "B": pytest.approx(0.0)}
    assert crit["stratified_pass"] is False
    assert crit["pass"] is False

    from tests.unit.soak_l2_aggregates import render_markdown

    rendered = render_markdown(aggregate(rows))
    assert "zone A:" in rendered
    assert "zone B:" in rendered
    assert "Low-tercile miss by arm × zone" in rendered
