"""Fixture and tool pins for the eval scoring pipeline.

Covers the five audited score_eval.py fixes (unplanted seeded exclusion,
explicit gate_action split, hardened validation, zero-cost rendering,
grade-C-excluding cost denominator), the paired --baseline diff, the
run_eval.py capture adapter and blind exporter, and the integrity of the
committed fixture itself. Synthetic inputs only — no live daemon data and
no accuracy claims.
"""

from __future__ import annotations

import hashlib
import json
from pathlib import Path
from typing import Any

import pytest

from tests.eval import run_eval, score_eval

REPO_ROOT = Path(__file__).resolve().parents[2]
FIXTURE_DIR = REPO_ROOT / "tests" / "eval" / "fixture"
GROUND_TRUTH = FIXTURE_DIR / "eval-ground-truth.json"


def _defect(did: str, status: str = "historical", primary: bool = True,
            grade: str = "A") -> dict[str, Any]:
    return {"id": did, "summary": f"defect {did}", "status": status,
            "evidence_grade": grade, "primary": primary}


def _gt_pr(pr: int, stratum: str, defects: list[dict[str, Any]],
           stress: bool = False) -> dict[str, Any]:
    return {"pr": pr, "stratum": stratum, "stress": stress,
            "base_sha": "a" * 40, "head_sha": "b" * 40, "defects": defects}


def _finding(fid: str, label: str, confidence: int | None = None,
             gate_action: str | None = None,
             matched: str | None = None, **over: Any) -> dict[str, Any]:
    f: dict[str, Any] = {"id": fid, "label": label,
                         "matched_defect_id": matched}
    if confidence is not None:
        f["confidence"] = confidence
    if gate_action is not None:
        f["gate_action"] = gate_action
    f.update(over)
    return f


def _run_pr(pr: int, findings: list[dict[str, Any]],
            candidates: int | None = 5, killed: int | None = 2,
            cost: float | None = 1.0,
            latency: float | None = 300.0) -> dict[str, Any]:
    return {"pr": pr, "cost_usd": cost, "latency_s": latency,
            "finder_candidates": candidates, "verifier_killed": killed,
            "findings": findings}


def _run(prs: list[dict[str, Any]], version: str = "v-test",
         **over: Any) -> dict[str, Any]:
    run = {"eval_set_version": version, "synthetic_smoke": True,
           "caduceus_sha": "test-sha",
           "finder_model": "f", "verifier_model": "v",
           "prompt_hash": "p", "config_hash": "c"}
    run.update(over)
    return {"run": run, "prs": prs}


def _gt(prs: list[dict[str, Any]], version: str | None = "v-test",
        **over: Any) -> dict[str, Any]:
    gt: dict[str, Any] = {"eval_set_version": version, "prs": prs}
    gt.update(over)
    return gt


# ---------------------------------------------------------------------------
# Audited fix 1: unplanted seeded defects
# ---------------------------------------------------------------------------

def test_unplanted_defects_excluded_from_recall_and_counted() -> None:
    gt = _gt([
        _gt_pr(1, "bug", [_defect("1-D1")]),
        _gt_pr(2, "seeded", [_defect("2-S1", status="planted")]),
        _gt_pr(3, "seeded", [_defect("3-S1", status="proposed-not-planted")]),
        _gt_pr(4, "seeded", [_defect("4-S1", status="proposed-not-planted")]),
    ])
    run = _run([
        _run_pr(1, [_finding("a", "true_defect", 80, "persist", "1-D1")]),
        _run_pr(2, [_finding("b", "true_defect", 80, "persist", "2-S1")]),
        _run_pr(3, []),
        _run_pr(4, []),
    ])
    result = score_eval.score(gt, run)
    assert result["recall"] == (2, 2)
    assert result["recall_all_defects_incl_grade_c"] == (2, 2)
    assert result["unplanted_seeded_defects"] == 2
    assert result["unplanted_seeded_ids"] == ["3-S1", "4-S1"]


def test_matching_an_unplanted_defect_is_rejected() -> None:
    gt = _gt([
        _gt_pr(1, "bug", [_defect("1-D1")]),
        _gt_pr(2, "seeded", [_defect("2-S1", status="proposed-not-planted")]),
    ])
    run = _run([
        _run_pr(1, []),
        _run_pr(2, [_finding("x", "true_defect", 80, "persist", "2-S1")]),
    ])
    errors = score_eval.validate(gt, run)
    assert any("unplanted" in e and "2-S1" in e for e in errors)


# ---------------------------------------------------------------------------
# Audited fix 2: explicit gate_action drives the posted/dropped split
# ---------------------------------------------------------------------------

def test_gate_action_overrides_the_confidence_heuristic() -> None:
    gt = _gt([_gt_pr(1, "clean", [])])
    run = _run([
        _run_pr(1, [
            _finding("low-persist", "false_positive", 30, "persist"),
            _finding("high-drop", "false_positive", 90, "drop"),
            _finding("no-action-low", "false_positive", 39),
            _finding("no-action-high", "false_positive", 41),
        ]),
    ])
    result = score_eval.score(gt, run)
    # explicit persist posts at confidence 30 despite the <40 heuristic;
    # explicit drop holds at confidence 90; absent gate_action falls back
    # to the heuristic (39 drops, 41 posts)
    assert result["posted_findings"] == 2
    assert result["dropped_findings"] == 2
    assert result["precision_overall"]["total"] == 2
    bands = {name for name, bp in result["precision_by_band"].items()}
    assert "mid40-69" in bands
    assert "low<40" in bands
    assert "dropped<40" not in bands


def test_dropped_findings_never_reach_precision_or_recall() -> None:
    gt = _gt([_gt_pr(1, "bug", [_defect("1-D1")])])
    run = _run([
        _run_pr(1, [
            _finding("hit", "true_defect", 85, "persist", "1-D1"),
            _finding("kill", "false_positive", 90, "drop"),
        ]),
    ])
    result = score_eval.score(gt, run)
    assert result["precision_overall"]["material"] == (1, 1)
    assert result["fp_per_pr"] == (0, 1)
    assert result["dropped_findings"] == 1


# ---------------------------------------------------------------------------
# Audited fix 3: validation hardening
# ---------------------------------------------------------------------------

def test_duplicate_prs_rejected_in_ground_truth_and_run() -> None:
    gt = _gt([_gt_pr(1, "clean", []), _gt_pr(1, "clean", [])])
    run = _run([_run_pr(1, [])])
    assert any("duplicate PR" in e for e in score_eval.validate(gt, run))

    gt_ok = _gt([_gt_pr(1, "clean", [])])
    run_dup = _run([_run_pr(1, []), _run_pr(1, [])])
    assert any("duplicate PR" in e
               for e in score_eval.validate(gt_ok, run_dup))


def test_matched_defect_id_on_non_true_defect_rejected() -> None:
    gt = _gt([_gt_pr(1, "bug", [_defect("1-D1")])])
    run = _run([
        _run_pr(1, [_finding("n", "style_or_nit", 60, "persist", "1-D1")]),
    ])
    assert any("not true_defect" in e for e in score_eval.validate(gt, run))


@pytest.mark.parametrize("bad", [101, -1, True, "82"])
def test_bad_confidence_rejected(bad: Any) -> None:
    gt = _gt([_gt_pr(1, "clean", [])])
    run = _run([_run_pr(1, [_finding("f", "false_positive", bad, "persist")])])
    assert any("confidence" in e for e in score_eval.validate(gt, run))


def test_killed_exceeding_candidates_rejected() -> None:
    gt = _gt([_gt_pr(1, "clean", [])])
    run = _run([_run_pr(1, [], candidates=3, killed=4)])
    assert any("exceeds" in e for e in score_eval.validate(gt, run))


@pytest.mark.parametrize("field,value", [
    ("finder_candidates", -1),
    ("verifier_killed", -2),
    ("cost_usd", -0.5),
    ("latency_s", -3),
    ("cost_usd", True),
    ("latency_s", "300"),
])
def test_negative_or_non_numeric_counts_costs_latency_rejected(
        field: str, value: Any) -> None:
    gt = _gt([_gt_pr(1, "clean", [])])
    run_pr = _run_pr(1, [])
    run_pr[field] = value
    run = _run([run_pr])
    assert any(field in e for e in score_eval.validate(gt, run))


def test_invalid_gate_action_rejected() -> None:
    gt = _gt([_gt_pr(1, "clean", [])])
    run = _run([
        _run_pr(1, [_finding("f", "false_positive", 50, "auto")]),
    ])
    assert any("gate_action" in e for e in score_eval.validate(gt, run))


def test_version_mismatch_refused() -> None:
    gt = _gt([_gt_pr(1, "clean", [])], version="v1")
    run = _run([_run_pr(1, [])], version="v2")
    assert any("mismatch" in e for e in score_eval.validate(gt, run))


@pytest.mark.parametrize("bad_version", [None, ""])
def test_missing_or_empty_run_version_rejected(bad_version: Any) -> None:
    gt = _gt([_gt_pr(1, "clean", [])], version="v1")
    run = _run([_run_pr(1, [])], version=bad_version)
    errors = score_eval.validate(gt, run)
    assert any("eval_set_version missing" in e for e in errors)


def test_precision_by_band_reconciles_with_overall() -> None:
    result = score_eval.score(score_eval.EXAMPLE_GT, score_eval.EXAMPLE_RUN)
    # every posted finding lands in exactly one reported band, so the band
    # decided counts must sum to the overall decided count (incl. the
    # low<40 bucket for gate-persisted findings below the drop band)
    overall = result["precision_overall"]["material"][1]
    banded = sum(bp["material"][1] for bp in result["precision_by_band"].values())
    assert banded == overall
    assert "low<40" in result["precision_by_band"]
    low = result["precision_by_band"]["low<40"]
    assert low["total"] == 1  # the explicit persist at confidence 30


# ---------------------------------------------------------------------------
# Audited fix 4: zero cost renders $0.00, never n/a
# ---------------------------------------------------------------------------

def test_zero_cost_renders_dollars() -> None:
    gt = _gt([_gt_pr(1, "bug", [_defect("1-D1")])])
    run = _run([
        _run_pr(1, [_finding("a", "true_defect", 80, "persist", "1-D1")],
                cost=0.0, latency=0.0),
    ])
    result = score_eval.score(gt, run)
    assert result["cost_usd_total"] == 0.0
    assert result["cost_per_scan_usd"] == 0.0
    assert result["cost_per_true_finding_usd"] == 0.0
    assert result["cost_per_recalled_defect_usd"] == 0.0
    text = score_eval.render(result)
    assert "$0.00" in text
    assert "per true finding n/a" not in text
    assert "per recalled defect n/a" not in text


def test_missing_cost_still_renders_na() -> None:
    gt = _gt([_gt_pr(1, "bug", [_defect("1-D1")])])
    run = _run([
        _run_pr(1, [_finding("a", "true_defect", 80, "persist", "1-D1")],
                cost=None),
    ])
    text = score_eval.render(score_eval.score(gt, run))
    assert "Cost:" not in text


# ---------------------------------------------------------------------------
# Audited fix 5: cost per recalled defect aligns with headline recall
# ---------------------------------------------------------------------------

def test_cost_per_recalled_defect_excludes_grade_c_only_recall() -> None:
    gt = _gt([
        _gt_pr(1, "bug", [_defect("1-D1", grade="C", primary=False)]),
        _gt_pr(2, "clean", []),
    ])
    run = _run([
        _run_pr(1, [_finding("a", "true_defect", 80, "persist", "1-D1")]),
        _run_pr(2, []),
    ])
    result = score_eval.score(gt, run)
    assert result["recall"] == (0, 0)
    assert result["recall_all_defects_incl_grade_c"] == (1, 1)
    assert result["cost_per_recalled_defect_usd"] is None


def test_cost_per_recalled_defect_counts_primary_recall() -> None:
    gt = _gt([
        _gt_pr(1, "bug", [_defect("1-D1")]),
        _gt_pr(2, "bug", [_defect("2-D1", grade="C", primary=False)]),
    ])
    run = _run([
        _run_pr(1, [_finding("a", "true_defect", 80, "persist", "1-D1")]),
        _run_pr(2, [_finding("b", "true_defect", 80, "persist", "2-D1")]),
    ], )
    result = score_eval.score(gt, run)
    # denominator is recalled primary defects (1), not all recalled (2)
    assert result["recall"] == (1, 1)
    assert result["cost_per_recalled_defect_usd"] == pytest.approx(2.0)


# ---------------------------------------------------------------------------
# Paired --baseline diff
# ---------------------------------------------------------------------------

def _paired_fixture() -> tuple[dict[str, Any], dict[str, Any], dict[str, Any]]:
    gt = _gt([
        _gt_pr(1, "bug", [_defect("1-D1")]),
        _gt_pr(2, "bug", [_defect("2-D1")], stress=True),
        _gt_pr(3, "seeded", [_defect("3-S1", status="planted")]),
        _gt_pr(4, "clean", []),
    ])
    base = _run([
        _run_pr(1, [_finding("a", "true_defect", 80, "persist", "1-D1")]),
        _run_pr(2, [_finding("b", "true_defect", 74, "persist", "2-D1")]),
        _run_pr(3, [_finding("c", "true_defect", 76, "persist", "3-S1")]),
        _run_pr(4, [_finding("d", "false_positive", 55, "persist")]),
    ], version="v-test")
    cand = _run([
        _run_pr(1, []),
        _run_pr(2, [_finding("b", "true_defect", 74, "persist", "2-D1")]),
        _run_pr(3, [_finding("c", "true_defect", 76, "persist", "3-S1")]),
        _run_pr(4, [_finding("d", "false_positive", 55, "persist")]),
    ], version="v-test")
    return gt, base, cand


def test_paired_diff_reports_flips_and_stress_split() -> None:
    gt, base, cand = _paired_fixture()
    comparison = score_eval.compare(gt, base, cand)
    assert comparison["gained_defects"] == []
    assert comparison["lost_defects"] == ["1-D1"]
    assert comparison["recall"]["baseline"] == [3, 3]
    assert comparison["recall"]["candidate"] == [2, 3]
    assert {flag.split(":")[0] for flag in comparison["regression_flags"]} == {
        "primary recall dropped", "material precision dropped >5pp",
    }
    # stress PR 2 keeps its recall; the flip happened on a standard PR
    assert comparison["by_stress"]["stress"]["recall"]["baseline"] == [1, 1]
    assert comparison["by_stress"]["stress"]["recall"]["candidate"] == [1, 1]
    assert comparison["by_stress"]["standard"]["recall"]["candidate"] == [1, 2]


def test_paired_diff_text_markdown_json_output(capsys: Any,
                                               tmp_path: Path) -> None:
    gt, base, cand = _paired_fixture()
    gt_path, base_path, cand_path = tmp_path / "gt.json", tmp_path / "b.json", tmp_path / "c.json"
    for path, data in ((gt_path, gt), (base_path, base), (cand_path, cand)):
        path.write_text(json.dumps(data))
    rc = score_eval.main(["--ground-truth", str(gt_path),
                          "--baseline", str(base_path),
                          "--findings", str(cand_path)])
    assert rc == 0
    text = capsys.readouterr().out
    assert "paired diff" in text
    assert "Lost:   1-D1" in text

    rc = score_eval.main(["--ground-truth", str(gt_path),
                          "--baseline", str(base_path),
                          "--findings", str(cand_path), "--markdown"])
    markdown = capsys.readouterr().out
    assert rc == 0
    assert "| Metric | Baseline | Candidate | Delta |" in markdown
    assert "not** an accuracy certification" in markdown

    rc = score_eval.main(["--ground-truth", str(gt_path),
                          "--baseline", str(base_path),
                          "--findings", str(cand_path), "--json"])
    payload = json.loads(capsys.readouterr().out)
    assert rc == 0
    assert payload["lost_defects"] == ["1-D1"]
    assert "delta_pp" in payload["material_precision"]


@pytest.mark.parametrize("prs", [1, 6])
@pytest.mark.parametrize("output", ["text", "markdown", "json"])
def test_paired_per_pr_outputs(prs: int, output: str, tmp_path: Path,
                               capsys: Any) -> None:
    gt = _gt([_gt_pr(i, "clean", [], stress=i == 0) for i in range(prs)])
    base = _run([_run_pr(i, []) for i in range(prs)])
    cand = _run([_run_pr(i, []) for i in range(prs)])
    base["prs"][0]["findings"] = [_finding("old", "false_positive")]
    cand["prs"][0]["findings"] = [
        _finding("a", "false_positive"), _finding("b", "false_positive"),
        *[_finding(f"nit{i}", "style_or_nit") for i in range(3)],
        _finding("drop", "false_positive", gate_action="drop"),
    ]
    args = ["--diff-baseline"]
    for name, data in (("gt", gt), ("base", base), ("cand", cand)):
        path = tmp_path / f"{name}.json"
        path.write_text(json.dumps(data))
        args.append(str(path))
    if output != "text":
        args.append(f"--{output}")
    assert run_eval.main(args) == 0
    out = capsys.readouterr().out
    if output == "json":
        paired = json.loads(out)
        for block, n in ((paired, prs), (paired["by_stress"]["stress"], 1)):
            for key, count in (("fp_per_pr", 2), ("fp_plus_nit_per_pr", 5)):
                assert block[key] == {
                    "baseline": [1, n], "candidate": [count, n],
                    "baseline_rate": 1 / n, "candidate_rate": count / n,
                    "delta_per_pr": (count - 1) / n,
                }
        assert paired["claim_truth_precision"]["delta_pp"] == pytest.approx(60)
        assert bool(paired["regression_flags"]) == (prs == 1)
        return

    if output == "text":
        assert "0/5 = 0.0% [95% CI" in out
    stress = next(line for line in out.splitlines() if "Stress (stress=true)" in line)
    for label, count in (("FP/PR", 2), ("FP+nit/PR", 5)):
        baseline = f"1/{prs} = {1 / prs:.2f}"
        candidate = f"{count}/{prs} = {count / prs:.2f}"
        delta = f"{(count - 1) / prs:+.4g}/PR"
        if output == "markdown":
            assert f"| {label} | {baseline} | {candidate} | {delta} |" in out
        else:
            row = next(line for line in out.splitlines() if line.startswith(f"{label}:"))
            assert row.split(":", 1)[1].strip() == f"{baseline} -> {candidate} ({delta})"
        assert f"{label} 1/1 = 1.00 -> {count}/1 = {count:.2f} (+{count - 1}/PR)" in stress


def test_per_pr_empty_population() -> None:
    paired = score_eval.compare(_gt([]), _run([]), _run([]))
    assert paired["regression_flags"] == []
    for block in (paired, *paired["by_stress"].values()):
        for key in ("fp_per_pr", "fp_plus_nit_per_pr"):
            assert block[key] == {
                "baseline": [0, 0], "candidate": [0, 0],
                "baseline_rate": None, "candidate_rate": None, "delta_per_pr": None,
            }
    text = score_eval.render_compare_text(paired)
    markdown = score_eval.render_compare_markdown(paired)
    for label in ("FP/PR", "FP+nit/PR"):
        row = next(line for line in text.splitlines() if line.startswith(f"{label}:"))
        assert row.endswith("0/0 (n/a) -> 0/0 (n/a) (n/a)")
        assert f"| {label} | 0/0 (n/a) | 0/0 (n/a) | n/a |" in markdown


@pytest.mark.parametrize("count,expected_exit", [(214, 0), (215, 3)])
def test_fp_regression_boundary(count: int, expected_exit: int, tmp_path: Path,
                                capsys: Any) -> None:
    # 214/400 - 114/400 rounds above 0.25 if the rates are divided first.
    def scans(fps: int) -> dict[str, Any]:
        return _run([_run_pr(i, [_finding(str(i), "false_positive")] if i < fps else [])
                     for i in range(400)])

    gt = _gt([_gt_pr(i, "clean", []) for i in range(400)])
    args = ["--fail-on-regression", "--json"]
    for option, data in (("ground-truth", gt), ("baseline", scans(114)),
                         ("findings", scans(count))):
        path = tmp_path / f"{option}.json"
        path.write_text(json.dumps(data))
        args.extend([f"--{option}", str(path)])
    assert score_eval.main(args) == expected_exit
    paired = json.loads(capsys.readouterr().out)
    assert paired["fp_per_pr"]["delta_per_pr"] == (count - 114) / 400
    assert [flag.split(":")[0] for flag in paired["regression_flags"]] == (
        ["FP/PR increased >0.25"] if expected_exit else [])


@pytest.mark.parametrize("true,total,expected_exit", [(3, 4, 0), (299, 400, 3), (0, 0, 0)])
def test_material_precision_regression_boundary(true: int, total: int, expected_exit: int) -> None:
    def run(hits: int, decided: int) -> dict[str, Any]:
        return _run([_run_pr(1, [
            _finding(str(i), "true_defect" if i < hits else "style_or_nit")
            for i in range(decided)
        ])])

    gt = _gt([_gt_pr(1, "clean", [])])
    base, candidate = run(4, 5), run(true, total)
    paired = score_eval.compare(gt, base, candidate)
    assert score_eval.regression_exit(paired) == expected_exit
    assert [flag.split(":")[0] for flag in paired["regression_flags"]] == (
        ["material precision dropped >5pp"] if expected_exit else [])
    assert score_eval.compare(gt, candidate, base)["regression_flags"] == []


def test_paired_diff_fail_on_regression_exit(tmp_path: Path) -> None:
    gt, base, cand = _paired_fixture()
    gt_path, base_path, cand_path = tmp_path / "gt.json", tmp_path / "b.json", tmp_path / "c.json"
    for path, data in ((gt_path, gt), (base_path, base), (cand_path, cand)):
        path.write_text(json.dumps(data))
    rc = score_eval.main(["--ground-truth", str(gt_path),
                          "--baseline", str(base_path),
                          "--findings", str(cand_path),
                          "--fail-on-regression"])
    assert rc == 3


def test_paired_diff_fail_on_regression_passes_when_stable(
        tmp_path: Path) -> None:
    gt, base, _ = _paired_fixture()
    gt_path, base_path, cand_path = tmp_path / "gt.json", tmp_path / "b.json", tmp_path / "c.json"
    for path, data in ((gt_path, gt), (base_path, base), (cand_path, base)):
        path.write_text(json.dumps(data))
    rc = score_eval.main(["--ground-truth", str(gt_path),
                          "--baseline", str(base_path),
                          "--findings", str(cand_path),
                          "--fail-on-regression"])
    assert rc == 0


def test_paired_diff_refuses_version_mismatch(tmp_path: Path) -> None:
    gt, base, _ = _paired_fixture()
    cand = _run([_run_pr(1, []), _run_pr(2, []), _run_pr(3, []),
                 _run_pr(4, [])], version="other-version")
    gt_path, base_path, cand_path = tmp_path / "gt.json", tmp_path / "b.json", tmp_path / "c.json"
    for path, data in ((gt_path, gt), (base_path, base), (cand_path, cand)):
        path.write_text(json.dumps(data))
    rc = score_eval.main(["--ground-truth", str(gt_path),
                          "--baseline", str(base_path),
                          "--findings", str(cand_path)])
    assert rc == 2


def test_compare_refuses_baseline_candidate_version_skew() -> None:
    gt, base, _ = _paired_fixture()
    gt["eval_set_version"] = None
    base["run"]["eval_set_version"] = "v-a"
    cand = json.loads(json.dumps(base))
    cand["run"]["eval_set_version"] = "v-b"
    with pytest.raises(SystemExit):
        score_eval.compare(gt, base, cand)


# ---------------------------------------------------------------------------
# run_eval.py --from-captures
# ---------------------------------------------------------------------------

def _row(rid: str, gate: str, *, verdict: str | None = None,
         gate_reason: str = "gate", conf: int = 77, sev: str = "warning",
         with_body: bool = True) -> dict[str, Any]:
    row: dict[str, Any] = {
        "finding_id": rid,
        "source_finder": "core",
        "category": "correctness",
        "title": f"row {rid}",
        "path": "src/x.rs",
        "line": 10,
        "line_end": 12,
        "symbol": None,
        "evidence": [{"path": "src/x.rs", "line_start": 10, "line_end": 12,
                      "snippet": "let x = 1;"}],
        "proposed_severity": sev,
        "effective_severity": sev,
        "finder_confidence": conf,
        "evidence_resolved": True,
        "union_n": 1,
        "verifier": ({"verdict": verdict, "confidence": 80,
                      "rationale": "", "category_agrees": True}
                     if verdict else None),
        "verifier_error": None,
        "span_read": "not_attempted",
        "verify_attempts": 1,
        "verify_sends": 1,
        "verifier_model_reported": None,
        "verifier_effort": None,
        "gate_action": gate,
        "gate_reason": gate_reason,
        "gate_secondary_reason": None,
        "gate_stratum": "gated",
        "persisted_severity": sev if gate == "persist" else None,
        "persisted_confidence": conf if gate == "persist" else None,
        "final_confidence": conf,
    }
    if with_body:
        row["body"] = "long explanation"
    return row


def _capture(pr: int, *, rows: list[dict[str, Any]], finder_drops: int = 0,
             micro_usd: int | None = 1_500_000,
             config_hash: str | None = "c" * 64,
             worker_sha: str | None = "0f11" * 16) -> dict[str, Any]:
    persisted = [r for r in rows if r["gate_action"] == "persist"]
    rec: dict[str, Any] = {
        "capture_schema_version": 1,
        "run_id": f"run-{pr}",
        "engine_version": "caduceus-engine-3",
        "gate_ran": True,
        "degraded": False,
        "started_at": "2026-12-28T10:00:00Z",
        "finished_at": "2026-12-28T10:05:00Z",
        "clusters": [{"representative": r, "members": [],
                      "static_tier": None,
                      "representative_evidence_resolved": True,
                      "evidence_union_n": 1} for r in persisted],
        "dropped": [r for r in rows if r["gate_action"] == "drop"],
        "finder_drops": [{"reason": "trim", "label": "x"}] * finder_drops,
        "pull_request": pr,
        "repository": "jrpbuilds/caduceus",
        "head_sha": "b" * 40,
        "merge_base_sha": "d" * 40,
        "system_template_sha256": "e" * 64,
    }
    if micro_usd is not None:
        rec["pooled_judged_micro_usd"] = micro_usd
    if config_hash is not None:
        rec["config_posture_sha256"] = config_hash
    if worker_sha is not None:
        rec["worker_binary_sha256"] = worker_sha
    return rec


def _capture_gt() -> dict[str, Any]:
    return {"eval_set_version": "v-test",
            "prs": [_gt_pr(613, "bug", [_defect("613-D1")]),
                    _gt_pr(720, "clean", [])]}


def test_from_captures_maps_counts_cost_latency_and_findings(
        tmp_path: Path, capsys: Any) -> None:
    cap_dir = tmp_path / "capture"
    cap_dir.mkdir()
    rows = [
        _row("keep-1", "persist", conf=82, sev="blocking"),
        _row("kill-1", "drop", verdict="refuted", gate_reason="refuted"),
        _row("kill-2", "drop", verdict="uncertain",
             gate_reason="below_drop_band"),
        _row("kept-drop", "drop", verdict="confirmed", gate_reason="gate"),
    ]
    (cap_dir / "SCHEMA").write_text("1")
    (cap_dir / "run-1.json").write_text(json.dumps(
        _capture(613, rows=rows, finder_drops=2,
                 worker_sha="0f11" * 16)))
    (cap_dir / "run-2.json").write_text("{ not json")
    foreign = dict(_capture(9999, rows=[], worker_sha="9" * 64, config_hash="8" * 64),
                   repository="elsewhere/fork", head_sha="6" * 40,
                   system_template_sha256="7" * 64, engine_version="other")
    (cap_dir / "run-0.json").write_text(json.dumps(foreign))
    (cap_dir / "run-4.json").write_text(json.dumps(
        _capture(720, rows=[_row("keep-720", "persist", conf=55)])))
    gt_path = tmp_path / "gt.json"
    gt_path.write_text(json.dumps(_capture_gt()))
    out = tmp_path / "run.json"

    rc = run_eval.main([
        "--from-captures", str(cap_dir), "--output", str(out),
        "--eval-set-version", "v-test", "--ground-truth", str(gt_path),
        "--allow-partial",
    ])
    assert rc == 0
    err = capsys.readouterr().err
    assert "not in ground truth" in err
    assert "corrupt capture" in err

    data = json.loads(out.read_text())
    assert data["run"]["eval_set_version"] == "v-test"
    assert data["run"]["caduceus_sha"] == "0f11" * 16
    assert data["run"]["system_template_sha256"] == "e" * 64
    assert data["run"]["config_hash"] == "c" * 64
    assert data["run"]["engine_version"] == "caduceus-engine-3"
    assert data["run"]["repository"] == "jrpbuilds/caduceus"
    assert data["run"]["provenance"] == "unverified"
    for field in ("finder_model", "verifier_model", "endpoint_id", "prompt_hash"):
        assert data["run"][field] is None
    assert data["prs"][0]["head_sha"] == "b" * 40
    assert data["prs"][0]["merge_base_sha"] == "d" * 40
    (cap_dir / "run-0.json").rename(cap_dir / "run-8.json")
    (cap_dir / "run-1.json").rename(cap_dir / "run-7.json")
    assert run_eval.main([
        "--from-captures", str(cap_dir), "--output", str(out),
        "--eval-set-version", "v-test", "--ground-truth", str(gt_path),
        "--allow-partial",
    ]) == 0
    assert json.loads(out.read_text()) == data
    assert [e["pr"] for e in data["prs"]] == [613, 720]
    entry = data["prs"][0]
    assert entry["finder_candidates"] == 4 + 2  # rows + finder drops
    assert entry["verifier_killed"] == 2  # refuted + below_drop_band only
    assert entry["cost_usd"] == 1.5
    assert entry["latency_s"] == 300.0
    posted = [f for f in entry["findings"] if f["gate_action"] == "persist"]
    assert len(posted) == 1
    assert posted[0]["id"] == "keep-1"
    assert posted[0]["confidence"] == 82
    assert posted[0]["severity"] == "blocking"
    assert posted[0]["title"] == "row keep-1"
    assert posted[0]["body"] == "long explanation"
    assert posted[0]["path"] == "src/x.rs"
    assert posted[0]["line"] == 10
    assert posted[0]["evidence"][0]["snippet"] == "let x = 1;"
    assert all(f["label"] is None for f in entry["findings"])
    dropped = [f for f in entry["findings"] if f["gate_action"] == "drop"]
    assert len(dropped) == 3


def test_from_captures_tolerates_schema1_without_optional_fields(
        tmp_path: Path) -> None:
    cap_dir = tmp_path / "capture"
    cap_dir.mkdir()
    (cap_dir / "run-9.json").write_text(json.dumps(
        _capture(720, rows=[_row("keep-9", "persist", with_body=False)],
                 config_hash=None, micro_usd=None, worker_sha=None)))
    out = tmp_path / "run.json"
    rc = run_eval.main(["--from-captures", str(cap_dir),
                        "--output", str(out),
                        "--eval-set-version", "v-test"])
    assert rc == 0
    data = json.loads(out.read_text())
    assert data["run"]["config_hash"] is None
    assert data["run"]["caduceus_sha"] is None
    assert data["run"]["engine_version"] == "caduceus-engine-3"
    assert data["run"]["provenance"] == "unverified"
    finding = data["prs"][0]["findings"][0]
    assert "body" not in finding or finding["body"] is None
    assert finding["confidence"] == 77
    assert data["prs"][0]["cost_usd"] is None


def test_from_captures_refuses_partial_by_default(
        tmp_path: Path, capsys: Any) -> None:
    cap_dir = tmp_path / "capture"
    cap_dir.mkdir()
    (cap_dir / "run-1.json").write_text("{ not json")
    (cap_dir / "run-2.json").write_text(json.dumps(
        _capture(613, rows=[])))
    gt_path = tmp_path / "gt.json"
    gt_path.write_text(json.dumps(_capture_gt()))
    out = tmp_path / "run.json"

    rc = run_eval.main(["--from-captures", str(cap_dir),
                        "--output", str(out),
                        "--eval-set-version", "v-test",
                        "--ground-truth", str(gt_path)])
    assert rc == 3
    err = capsys.readouterr().err
    assert "corrupt capture" in err
    assert "no capture" in err and "720" in err
    assert "capture problem" in err

    rc = run_eval.main(["--from-captures", str(cap_dir),
                        "--output", str(out),
                        "--eval-set-version", "v-test",
                        "--ground-truth", str(gt_path),
                        "--allow-partial"])
    assert rc == 0
    partial = json.loads(out.read_text())
    assert [row["pr"] for row in partial["prs"]] == [613]
    assert partial["run"]["provenance"] == "unverified"
    assert any("no scan entry" in e for e in score_eval.validate(_capture_gt(), partial))


def test_from_captures_skips_unstamped_and_bad_records(
        tmp_path: Path, capsys: Any) -> None:
    cap_dir = tmp_path / "capture"
    cap_dir.mkdir()
    rec = _capture(613, rows=[])
    rec["pull_request"] = 0
    (cap_dir / "run-0.json").write_text(json.dumps(rec))
    (cap_dir / "run-bad.json").write_text("[]")
    out = tmp_path / "run.json"
    rc = run_eval.main(["--from-captures", str(cap_dir),
                        "--output", str(out),
                        "--eval-set-version", "v-test",
                        "--allow-partial"])
    assert rc == 0
    err = capsys.readouterr().err
    assert "unstamped" in err
    assert "not a JSON object" in err
    data = json.loads(out.read_text())
    assert data["prs"] == []
    assert data["run"]["caduceus_sha"] is None
    assert data["run"]["config_hash"] is None


@pytest.mark.parametrize("field,value", [
    ("repository", "elsewhere/fork"),
    ("pull_request", 613),
    ("head_sha", "f" * 40),
    ("worker_binary_sha256", "f" * 64),
    ("engine_version", "another-engine"),
    ("system_template_sha256", "f" * 64),
    ("config_posture_sha256", "f" * 64),
    ("execution_regime", "one"),
    ("gate_signal", "one"),
    ("route_class", "one"),
    ("worker_binary_sha256", None),
    ("capture_schema_version", 8),
    ("eval_set_version", "different"),
    ("eval_set_version", ""),
    ("duplicate PR", 613),
])
def test_from_captures_refuses_contradictions_before_writing(
        tmp_path: Path, capsys: Any, field: str, value: Any) -> None:
    gt = tmp_path / "gt.json"
    gt.write_text(json.dumps(_capture_gt()))
    out = tmp_path / "out.json"
    out.write_text("untouched")
    (tmp_path / "run-1.json").write_text(json.dumps(_capture(613, rows=[])))
    other = _capture(720, rows=[])
    version = "v-test"
    if field == "eval_set_version":
        version = value
    elif field == "duplicate PR":
        fixture = _capture_gt()
        fixture["prs"].append(_gt_pr(value, "clean", []))
        gt.write_text(json.dumps(fixture))
    else:
        other[field] = value
    (tmp_path / "run-2.json").write_text(json.dumps(other))
    for flags in (["--allow-partial"], []):
        assert run_eval.main([
            "--from-captures", str(tmp_path), "--output", str(out),
            "--ground-truth", str(gt), "--eval-set-version", version, *flags,
        ]) != 0
        error = capsys.readouterr().err
        assert ("duplicate PR" if field == "pull_request" else field) in error
        assert out.read_text() == "untouched"


def test_from_captures_planted_patch_and_paired_provenance(
        tmp_path: Path, capsys: Any) -> None:
    gt = json.loads(GROUND_TRUTH.read_text())
    gt["prs"] = [p for p in gt["prs"] if p["pr"] in (725, 847)]
    planted, proposal = sorted(gt["prs"], key=lambda p: p["pr"])
    fixture = tmp_path / "gt.json"
    fixture.write_text(json.dumps(gt))
    meta = tmp_path / "metadata.json"
    out = tmp_path / "out.json"
    for pr in gt["prs"]:
        rec = dict(_capture(pr["pr"], rows=[]), head_sha=pr["head_sha"])
        (tmp_path / f"run-{pr['pr']}.json").write_text(json.dumps(rec))
    args = ["--from-captures", str(tmp_path), "--ground-truth", str(fixture),
            "--eval-set-version", gt["eval_set_version"], "--output", str(out)]
    assert run_eval.main(args) == 0
    original = json.loads(out.read_text())
    assert original["run"]["provenance"] == "unverified"
    assert run_eval.main(["--diff-baseline", str(fixture), str(out), str(out)]) == 2
    assert "provenance" in capsys.readouterr().err
    assert all(not p.get("patch_sha256") for p in original["prs"])

    patched = dict(_capture(725, rows=[]), head_sha="1" * 40)
    (tmp_path / "run-725.json").write_text(json.dumps(patched))
    assert run_eval.main([*args, "--allow-partial"]) != 0
    assert "head_sha" in capsys.readouterr().err
    assert json.loads(out.read_text()) == original

    patch = {"frozen_head_sha": planted["head_sha"], "head_sha": patched["head_sha"],
             "patch_sha256": planted["defects"][0]["patch_sha256"]}
    metadata = {"eval_set_version": gt["eval_set_version"],
                "repository": "jrpbuilds/caduceus", "finder_model": "finder",
                "verifier_model": "verifier", "endpoint_id": "offline",
                "capture_ids": {"725": "run-725", "847": "run-847"},
                "prompt_hash": "2" * 64, "patches": {"725-S1": patch}}
    args.extend(["--run-metadata", str(meta)])
    for field in patch:
        bad = dict(patch, **{field: "0" * len(patch[field])})
        meta.write_text(json.dumps(dict(metadata, patches={"725-S1": bad})))
        assert run_eval.main([*args, "--allow-partial"]) != 0
        assert field in capsys.readouterr().err
        assert json.loads(out.read_text()) == original
    for bad, message in [
        (dict(metadata, capture_ids={"725": "different", "847": "run-847"}), "run_id"),
        (dict(metadata, patches={"847-S1": patch}), "unplanted"),
        (dict(metadata, patches={"725-S1": dict(patch, head_sha=planted["head_sha"])}),
         "head_sha"),
    ]:
        meta.write_text(json.dumps(bad))
        assert run_eval.main([*args, "--allow-partial"]) != 0
        assert message in capsys.readouterr().err
        assert json.loads(out.read_text()) == original
    meta.write_text(json.dumps(metadata))
    assert run_eval.main(args) == 0
    base = json.loads(out.read_text())
    assert base["run"]["provenance"] == "verified"
    scans = {entry["pr"]: entry for entry in base["prs"]}
    assert patch.items() <= scans[725].items()
    assert scans[proposal["pr"]]["head_sha"] == proposal["head_sha"]
    assert score_eval.validate(gt, base) == []
    assert run_eval.main(["--diff-baseline", str(fixture), str(out), str(out)]) == 0
    assert "provenance verified" in capsys.readouterr().out
    scored = score_eval.score(gt, base)
    assert scored["scanned_prs"] == 2
    assert scored["missed_defects"] == ["725-S1"]
    assert scored["recall"] == (0, 1)
    assert scored["unplanted_seeded_ids"] == ["847-S1"]

    candidate = json.loads(out.read_text())
    candidate["run"].update(caduceus_sha="9" * 64, engine_version="new",
                            config_hash="8" * 64, system_template_sha256="7" * 64)
    assert score_eval.validate(gt, candidate) == []
    assert score_eval.compare(gt, base, candidate)["regression_flags"] == []
    scan = next(p for p in candidate["prs"] if p["pr"] == proposal["pr"])
    scan["head_sha"] = "4" * 40
    with pytest.raises(SystemExit, match="head_sha"):
        score_eval.compare(gt, base, candidate)
    scan["head_sha"] = proposal["head_sha"]
    for other in (original, _run(base["prs"], version=gt["eval_set_version"]),
                  {"run": {"eval_set_version": gt["eval_set_version"]}, "prs": base["prs"]}):
        with pytest.raises(SystemExit, match="provenance"):
            score_eval.compare(gt, base, other)
    del candidate["run"]["endpoint_id"]
    assert any("endpoint_id" in e for e in score_eval.validate(gt, candidate))
    scans[725]["patch_sha256"] = "0" * 64
    assert any("patch_sha256" in e for e in score_eval.validate(gt, base))


# ---------------------------------------------------------------------------
# run_eval.py --blind-export
# ---------------------------------------------------------------------------

def _blind_input() -> dict[str, Any]:
    return _run([
        _run_pr(613, [_finding("f1", "true_defect", 82, "persist",
                               matched="613-D1", path="src/x.rs",
                               line=10,
                               **{"title": "Blocking race in scheduler",
                                  "body": "confidence: 82, high band, >=70",
                                  "severity": "blocking",
                                  "source_finder": "core",
                                  "remediation": "fix it",
                                  "verifier": {"verdict": "confirmed"},
                                  "gate_reason": "gate",
                                  "evidence": [
                                      {"path": "src/x.rs", "line_start": 1,
                                       "line_end": 2,
                                       "snippet": "mid band 40-69 <40"}]})]),
        _run_pr(720, [_finding("f2", None, 55, "persist", path="src/y.rs",
                               line=20,
                               **{"title": "Suggestion about naming",
                                  "body": "warning: check this"})]),
    ], version="v-test")


def test_blind_export_strips_keys_and_scrubs_leakage(tmp_path: Path, capsys: Any) -> None:
    src = tmp_path / "run.json"
    blind = tmp_path / "blind.json"
    key = tmp_path / "key.json"
    source = _blind_input()
    source["run"]["note"] = "PR 613"
    first = source["prs"][0]["findings"][0]
    first.update(pull_request=613, unknown="true_defect")
    first["body"] += " PR #613, f1, 613-D1, true_defect"
    first["evidence"][0].update(pr=613, answer="true_defect")
    source["prs"][0]["findings"].append(
        _finding("f1-detail", "false_positive", body="Related: f1 and 613-D1",
                 evidence=["warning: check this"]))
    second = source["prs"][1]["findings"][0]
    second["body"] += ". See f1-detail, /pull/613 and src/pull/123/data.rs"
    second["body"] += ". Compare refs/pull/613/head with refs/pull/720/merge."
    second["evidence"] = [
        {"path": "src/y.rs", "line_start": 20, "line_end": 22,
         "snippet": "Compare 613-D1 in [review](https://github.com/org/repo/pull/613/files)."},
        {"path": "src/refs/pull/123/head",
         "snippet": "See [review](/org/repo/pull/613/files) and [diff]( </org/repo/pull/720>)."},
        "git diff origin/main...refs/pull/613/head",
        "git log refs/pull/613/head..refs/pull/720/merge",
        "Keep test.refs/pull/123/merge",
        "Keep /src/tests/pull/123/data.rs and [docs](https://example.com/org/repo/pull/123).",
        "See /pull/720#discussion_r123 or https://example.com/pull/123",
        "From https://api.github.com/repos/org/repo/pulls/613, line 20.",
    ]
    src.write_text(json.dumps(source))
    rc = run_eval.main(["--blind-export", str(src), str(blind),
                        "--key-out", str(key), "--seed", "42"])
    assert rc == 0
    assert "seed 42" not in capsys.readouterr().err

    data = json.loads(blind.read_text())
    assert data["run"] == {"blind_export": True, "eval_set_version": "v-test"}
    items = data["items"]
    assert [i["item_id"] for i in items] == [1, 2]
    assert all("pr" not in i for i in items)

    for item in items:
        for finding in item["findings"]:
            for stripped in ("confidence", "band", "severity", "verifier",
                             "gate_action", "gate_reason", "source_finder",
                             "remediation", "matched_defect_id", "label"):
                assert stripped not in finding, stripped

    rendered = items[1]["findings"][0]
    assert rendered["path"] == "src/x.rs" and rendered["line"] == 10
    assert "race in scheduler" in rendered["title"]
    assert rendered["evidence"] == [{"path": "src/x.rs", "line_start": 1, "line_end": 2,
                                     "snippet": "[scrubbed] [scrubbed] [scrubbed]"}]
    assert items[1]["findings"][1]["body"] == "Related: [scrubbed] and [scrubbed]"
    assert items[1]["findings"][1]["evidence"] == ["[scrubbed]: check this"]
    other = items[0]["findings"][0]
    assert other["body"] == (
        "[scrubbed]: check this. See [scrubbed], [scrubbed] and src/pull/123/data.rs. "
        "Compare [scrubbed] with [scrubbed].")
    assert other["evidence"] == [
        {"path": "src/y.rs", "line_start": 20, "line_end": 22,
         "snippet": "Compare [scrubbed] in [review]([scrubbed])."},
        {"path": "src/refs/pull/123/head",
         "snippet": "See [review]([scrubbed]) and [diff]( <[scrubbed]>)."},
        "git diff origin/main...[scrubbed]",
        "git log [scrubbed]..[scrubbed]",
        "Keep test.refs/pull/123/merge",
        "Keep /src/tests/pull/123/data.rs and [docs](https://example.com/org/repo/pull/123).",
        "See [scrubbed] or https://example.com/pull/123",
        "From [scrubbed], line 20.",
    ]
    blob = json.dumps(data).lower()
    for leak in ("blocking", "warning", "suggestion", "confidence: 82",
                 "confidence 82", "high band", "mid band", ">=70", "40-69",
                 "<40", "true_defect", "613", "720", "false_positive", "seed",
                 "unknown", "pull_request", "f1", "f2"):
        assert leak not in blob, leak
    assert "[scrubbed]" in blob

    sealed = json.loads(key.read_text())
    assert sealed["seed"] == 42
    assert [sealed["items"][str(i["item_id"])]["pr"] for i in items] == [720, 613]
    # Raters may return their rows in any order.
    restored = []
    for item in reversed(items):
        entry = sealed["items"][str(item["item_id"])]
        for f in reversed(item["findings"]):
            restored.append((entry["pr"], entry["finding_ids"][f["id"]]))
    assert restored == [(613, "f1-detail"), (613, "f1"), (720, "f2")]
    assert len({f["id"] for i in items for f in i["findings"]}) == 3
    assert key.stat().st_mode & 0o077 == 0


def test_blind_export_same_seed_is_deterministic(tmp_path: Path) -> None:
    src = FIXTURE_DIR / "baseline-synthetic.json"
    first, second = tmp_path / "b1.json", tmp_path / "b2.json"
    k1, k2 = tmp_path / "k1.json", tmp_path / "k2.json"
    for blind, key in ((first, k1), (second, k2)):
        assert run_eval.main(["--blind-export", str(src), str(blind),
                              "--key-out", str(key), "--seed", "42"]) == 0
    assert first.read_bytes() == second.read_bytes()
    assert k1.read_bytes() == k2.read_bytes()
    sealed = json.loads(k1.read_text())
    assert sealed["seed"] == 42
    blob = first.read_text()
    for leak in ("s-732-fp", "732", "false_positive", "true_defect", "matched_defect_id"):
        assert leak not in blob
    restored = {}
    for item in json.loads(blob)["items"]:
        entry = sealed["items"][str(item["item_id"])]
        restored[entry["pr"]] = [entry["finding_ids"][f["id"]] for f in item["findings"]]
    assert restored == {p["pr"]: [f["id"] for f in p["findings"]]
                        for p in json.loads(src.read_text())["prs"]}


def test_blind_export_requires_sealed_key(tmp_path: Path) -> None:
    src = tmp_path / "run.json"
    blind = tmp_path / "blind.json"
    src.write_text(json.dumps(_blind_input()))
    with pytest.raises(SystemExit):
        run_eval.main(["--blind-export", str(src), str(blind)])
    assert not blind.exists()


def test_blind_export_refuses_colliding_paths(tmp_path: Path) -> None:
    src, blind, key = (tmp_path / name for name in ("run.json", "blind.json", "key.json"))
    original = json.dumps(_blind_input())
    src.write_text(original)
    alias = tmp_path / "alias"
    alias.symlink_to(blind)
    for output, sealed in ((blind, blind), (blind, alias), (src, key), (blind, src)):
        assert run_eval.main(["--blind-export", str(src), str(output),
                              "--key-out", str(sealed)]) != 0
        assert src.read_text() == original
        assert not blind.exists() and not key.exists()
    key.write_text("do not overwrite")
    blind.hardlink_to(key)
    assert run_eval.main(["--blind-export", str(src), str(blind), "--key-out", str(key)]) != 0
    assert blind.read_text() == key.read_text() == "do not overwrite"


# ---------------------------------------------------------------------------
# run_eval.py --diff-baseline delegation
# ---------------------------------------------------------------------------

def test_diff_baseline_delegates_to_scorer(tmp_path: Path, capsys: Any) -> None:
    rc = run_eval.main([
        "--diff-baseline", str(GROUND_TRUTH),
        str(FIXTURE_DIR / "baseline-synthetic.json"),
        str(FIXTURE_DIR / "candidate-synthetic.json"),
    ])
    assert rc == 0
    assert "paired diff" in capsys.readouterr().out


def test_diff_baseline_markdown_flag_passthrough(tmp_path: Path,
                                                 capsys: Any) -> None:
    rc = run_eval.main([
        "--diff-baseline", str(GROUND_TRUTH),
        str(FIXTURE_DIR / "baseline-synthetic.json"),
        str(FIXTURE_DIR / "candidate-synthetic.json"), "--markdown",
    ])
    assert rc == 0
    assert "## Eval fixture paired diff" in capsys.readouterr().out


# ---------------------------------------------------------------------------
# Committed fixture integrity
# ---------------------------------------------------------------------------

def test_fixture_ground_truth_integrity() -> None:
    gt = json.loads(GROUND_TRUTH.read_text())
    assert gt["eval_set_version"] == "2026-12-28-v1"
    prs = gt["prs"]
    assert len(prs) == 39
    entries = {e["pr"]: e for e in prs}
    assert len(entries) == 39
    assert 817 not in entries

    hex40 = set("0123456789abcdef")
    for pr, entry in entries.items():
        for key in ("base_sha", "head_sha"):
            sha = entry[key]
            assert len(sha) == 40 and set(sha) <= hex40, (pr, key)
        if entry["stratum"] == "clean":
            assert entry["defects"] == [], pr
        assert isinstance(entry["stress"], bool)
    assert {pr for pr, e in entries.items() if e["stress"]} == \
        {718, 919, 1118}

    defect_ids = [d["id"] for e in prs for d in e["defects"]]
    assert len(defect_ids) == len(set(defect_ids))
    planted = [d for e in prs for d in e["defects"]
               if d["status"] == "planted"]
    assert [d["id"] for d in planted] == ["725-S1"]
    for d in planted:
        patch = FIXTURE_DIR / d["patch_file"]
        assert patch.is_file()
        digest = hashlib.sha256(patch.read_bytes()).hexdigest()
        assert digest == d["patch_sha256"]


def test_synthetic_smoke_pair_scores_clean_end_to_end(
        capsys: Any, tmp_path: Path) -> None:
    gt = json.loads(GROUND_TRUTH.read_text())
    base = json.loads((FIXTURE_DIR / "baseline-synthetic.json").read_text())
    cand = json.loads((FIXTURE_DIR / "candidate-synthetic.json").read_text())
    assert base["run"]["synthetic_smoke"] is True
    assert cand["run"]["synthetic_smoke"] is True
    assert score_eval.validate(gt, base) == []
    assert score_eval.validate(gt, cand) == []

    gt_path, base_path, cand_path = (tmp_path / "gt.json", tmp_path / "b.json",
                                     tmp_path / "c.json")
    for path, data in ((gt_path, gt), (base_path, base), (cand_path, cand)):
        path.write_text(json.dumps(data))
    assert score_eval.main(["--ground-truth", str(gt_path),
                            "--findings", str(base_path)]) == 0
    capsys.readouterr()
    assert score_eval.main(["--ground-truth", str(gt_path),
                            "--baseline", str(base_path),
                            "--findings", str(cand_path)]) == 0
    out = capsys.readouterr().out
    assert "Gained: 645-D1" in out
    assert "Lost:   1118-D1" in out


def test_scorer_example_exits_zero(capsys: Any) -> None:
    assert score_eval.main(["--example"]) == 0
    assert "paired" not in capsys.readouterr().out.lower()
    assert score_eval.main(["--example", "--json"]) == 0
    payload = json.loads(capsys.readouterr().out)
    assert payload["run"]["eval_set_version"] == "synthetic-example"
