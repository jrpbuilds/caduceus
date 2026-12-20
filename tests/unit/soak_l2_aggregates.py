#!/usr/bin/env python3
"""L2 lab-soak aggregates (B4, read-only, offline).

Reads `l2-lab-soak-run/1` JSONL rows written by the B3 lab
runner (`tests/eval/lab_soak_test.rs`, PR #762) and prints the
soak-plan §5 measurement tables as markdown: per-arm defect
found/missed with Wilson CIs (pooled + per-case, by tercile/
kind/zone), paired arm deltas, nudge-compliance reconstruction,
spend sums, and the J-B pass criteria evaluated as labelled
provisional readouts. Stdlib only; opens files read-only; no
live model calls, no mutation of inputs.

Optional capture join: pass `--capture-dir DIR` with retained
`run-*.json` captures. Rows join by `run_id` when the row
carries one; otherwise by an exact lane-signature match
(changed_files/total_churn/sampled + per-lane rounds/examined)
only when the signature is unique — ambiguous or unmatched
rows stay unjoined and are counted. Joined captures supply
the disjoint usage legs for billed-equivalent sums; without
a join, spend is counted prompt/completion tokens only and
labelled as such.

Nudge compliance is *reconstructed*, not recorded: B3.1's
runner-side spy records that the nudge fired (`nudge_fired` /
`nudge_round`, a global send ordinal across interleaved
lanes), but per-lane examined-at-fire counts are not in any
artifact. Eligibility below is therefore a labelled proxy
(lane still running at/after the earliest possible fire
round); exact post-fire gains are unmeasurable from final
counts — see `nudge_compliance` docstring.

Usage:
  soak_l2_aggregates.py [JSONL ...] [--capture-dir DIR]
Defaults: $CADUCEUS_LAB_SOAK_OUT or ./lab-soak-runs.jsonl.
"""

from __future__ import annotations

import collections
import glob
import json
import math
import os
import statistics
import sys
from collections.abc import Mapping, Sequence
from typing import Any

SCHEMA = "l2-lab-soak-run/1"
ARM_CONTROL = "a-control"
ARM_ORDER = "b-order"
ARM_NUDGE = "c-order-nudge"
ARM_ORDER_ALL = [ARM_CONTROL, ARM_ORDER, ARM_NUDGE]

# Catalogue leg ratios vs the model's own input (miss) rate,
# from the standard cards already used for USD judging
# (coordinator-store usd-support-detail 2026-12-18): finder
# (DeepSeek list) read 0.02x, writes at input rate (no write
# premium), output 4x input; verifier (Haiku) read 0.1x,
# 5-min write 1.25x, output 5x input (<=100K prompt tier).
FINDER_READ_W = 0.02
FINDER_WRITE_W = 1.0
FINDER_OUTPUT_W = 4.0
HAIKU_READ_W = 0.1
HAIKU_WRITE_W = 1.25
HAIKU_OUTPUT_W = 5.0


def wilson(found: int, total: int, z: float = 1.96) -> tuple[float, float]:
    """Wilson 95% CI for a binomial proportion; (0, 1) at n=0."""
    if total <= 0:
        return (0.0, 1.0)
    p = found / total
    denom = 1.0 + z * z / total
    centre = (p + z * z / (2 * total)) / denom
    half = (z * math.sqrt(p * (1 - p) / total + z * z / (4 * total * total))) / denom
    return (max(0.0, centre - half), min(1.0, centre + half))


def load_jsonl(paths: Sequence[str]) -> tuple[list[dict[str, Any]], int, int]:
    """Load run rows. Returns (rows_in_schema, unparseable, off_schema)."""
    rows: list[dict[str, Any]] = []
    unparseable = 0
    off_schema = 0
    for path in paths:
        with open(path, encoding="utf-8") as fh:
            for line in fh:
                line = line.strip()
                if not line:
                    continue
                try:
                    rec = json.loads(line)
                except Exception:
                    unparseable += 1
                    continue
                if not isinstance(rec, dict) or rec.get("schema") != SCHEMA:
                    off_schema += 1
                    continue
                rows.append(rec)
    return rows, unparseable, off_schema


def load_captures(capture_dir: str) -> tuple[dict[str, dict[str, Any]], int]:
    """Load retained captures keyed by run_id. Returns (by_run_id, unparseable)."""
    by_id: dict[str, dict[str, Any]] = {}
    unparseable = 0
    for path in sorted(glob.glob(os.path.join(capture_dir, "run-*.json"))):
        try:
            with open(path, encoding="utf-8") as fh:
                rec = json.load(fh)
        except Exception:
            unparseable += 1
            continue
        # Valid JSON is not necessarily a capture object: a list or
        # scalar payload (or an object without a usable run_id) is
        # unparseable here, never a crash or a silent drop.
        if not isinstance(rec, dict):
            unparseable += 1
            continue
        run_id = rec.get("run_id")
        if isinstance(run_id, str) and run_id:
            by_id[run_id] = rec
        else:
            unparseable += 1
    return by_id, unparseable


def _lane_signature_from_row(row: Mapping[str, Any]) -> tuple | None:
    cap = row.get("capture")
    lanes = row.get("lanes")
    if not isinstance(cap, dict) or not isinstance(lanes, list):
        return None
    return _hashable_sig(
        (
            cap.get("changed_files"),
            cap.get("total_churn"),
            cap.get("sampled"),
            tuple(
                (l.get("lane"), l.get("rounds_run"), l.get("examined_priority_count"))
                for l in lanes
                if isinstance(l, dict)
            ),
        )
    )


def _lane_signature_from_capture(rec: Mapping[str, Any]) -> tuple | None:
    stats = rec.get("finder_lane_loop_stats")
    if not isinstance(stats, list):
        return None
    return _hashable_sig(
        (
            rec.get("changed_files"),
            rec.get("total_churn"),
            rec.get("sampled"),
            tuple(
                (s.get("lane"), s.get("rounds_run"), s.get("examined_priority_count"))
                for s in stats
                if isinstance(s, dict)
            ),
        )
    )


def _hashable_sig(sig: tuple) -> tuple | None:
    """A signature is a dict key; hostile JSON can smuggle a list or
    object into a component, which must read as 'no signature',
    never as an unhashable-type crash during the join."""
    try:
        hash(sig)
    except TypeError:
        return None
    return sig


def join_captures(
    rows: list[dict[str, Any]], captures: Mapping[str, dict[str, Any]]
) -> dict[str, int]:
    """Attach `capture_rec` + `join_method` to rows where a unique join exists.

    Priority: explicit row `run_id` > unique lane-signature match.
    Ambiguous signature matches never join: same signature on
    >1 capture, or >1 row competing for one capture (joining
    both would double-count that capture's spend). Returns
    join counts.
    """
    by_sig: dict[tuple, list[str]] = collections.defaultdict(list)
    for run_id, rec in captures.items():
        sig = _lane_signature_from_capture(rec)
        if sig is not None:
            by_sig[sig].append(run_id)
    # Pre-count competing rows per signature (run_id-joined rows
    # do not compete for a signature capture).
    row_sigs: list[tuple | None] = []
    sig_row_count: collections.Counter = collections.Counter()
    for row in rows:
        rid = row.get("run_id")
        if isinstance(rid, str) and rid in captures:
            row_sigs.append(None)
            continue
        sig = _lane_signature_from_row(row)
        row_sigs.append(sig)
        if sig is not None:
            sig_row_count[sig] += 1
    counts = {"run_id": 0, "signature": 0, "unmatched": 0, "ambiguous": 0}
    for row, sig in zip(rows, row_sigs):
        rec = None
        method = None
        run_id = row.get("run_id")
        if isinstance(run_id, str) and run_id in captures:
            rec = captures[run_id]
            method = "run_id"
        else:
            hits = by_sig.get(sig, []) if sig is not None else []
            if hits and (len(hits) > 1 or sig_row_count[sig] > 1):
                counts["ambiguous"] += 1
            elif len(hits) == 1:
                rec = captures[hits[0]]
                method = "signature"
        if rec is not None:
            row["capture_rec"] = rec
            row["join_method"] = method
            counts[method] += 1
        else:
            counts["unmatched"] += 1
    return counts


def _billed_equiv_one(
    usage: Mapping[str, Any], read_w: float, write_w: float, output_w: float
) -> tuple[float, bool]:
    """Billed-equivalent input-rate tokens for one usage row.

    Complete when the disjoint legs are all reported or the
    reported legs reconcile with the reported total (Slice A
    identity-keyed rule, #741); otherwise falls back to counted
    prompt+completion and flags incomplete.
    """
    prompt = usage.get("prompt_tokens")
    completion = usage.get("completion_tokens")
    total = usage.get("total_tokens")
    counted = (prompt or 0) + (completion or 0)
    if total is None:
        total = counted if counted else None
    uncached = usage.get("input_uncached")
    read = usage.get("cache_read")
    write = usage.get("cache_write")
    out_vis = usage.get("output_visible")
    reasoning = usage.get("reasoning")
    legs = [uncached, read, write, out_vis, reasoning]
    reported = [x for x in legs if x is not None]
    if not reported or prompt is None:
        return (float(counted), False)
    leg_sum = sum(x for x in reported)
    # All-legs means all five disjoint legs; three reported legs
    # with the rest silently zeroed would undercount billed
    # tokens while claiming completeness.
    complete = all(x is not None for x in legs) or (
        total is not None and leg_sum == total
    )
    if not complete:
        return (float(counted), False)
    weighted = (
        (uncached or 0)
        + read_w * (read or 0)
        + write_w * (write or 0)
        + output_w * ((out_vis or 0) + (reasoning or 0))
    )
    return (float(weighted), True)


def billed_equivalent(capture: Mapping[str, Any]) -> tuple[float, int, int]:
    """(billed-equivalent tokens, incomplete rows, total rows) over capture legs."""
    total_billed = 0.0
    incomplete = 0
    n = 0
    for key, (rw, ww, ow) in (
        ("finder_usage_responses", (FINDER_READ_W, FINDER_WRITE_W, FINDER_OUTPUT_W)),
        ("verifier_usage_responses", (HAIKU_READ_W, HAIKU_WRITE_W, HAIKU_OUTPUT_W)),
    ):
        rows = capture.get(key)
        if not isinstance(rows, list):
            continue
        for usage in rows:
            if usage is None:
                continue
            n += 1
            value, complete = _billed_equiv_one(usage, rw, ww, ow)
            total_billed += value
            if not complete:
                incomplete += 1
    return (total_billed, incomplete, n)


def scored_rows(rows: Sequence[Mapping[str, Any]]) -> list[Mapping[str, Any]]:
    """Run rows eligible for defect/spend denominators (error-free)."""
    return [r for r in rows if not r.get("error")]


def defect_aggregates(
    rows: Sequence[Mapping[str, Any]],
) -> dict[str, Any]:
    """Per-arm defect found/missed with Wilson CIs, pooled + by tercile/kind/zone."""

    def tally(defects: list[dict[str, Any]]) -> dict[str, Any]:
        total = len(defects)
        found = sum(1 for d in defects if d.get("found"))
        lo, hi = wilson(found, total)
        return {
            "total": total,
            "found": found,
            "missed": total - found,
            "miss_rate": (total - found) / total if total else None,
            "miss_ci95": [1 - hi, 1 - lo] if total else [0.0, 1.0],
            "severity_misses": sum(1 for d in defects if d.get("severity_miss")),
        }

    arms: dict[str, Any] = {}
    for arm in ARM_ORDER_ALL:
        arm_rows = [r for r in rows if r.get("arm") == arm]
        if not arm_rows:
            continue
        all_defects = [d for r in arm_rows for d in (r.get("defects") or [])]
        by_tercile = {
            t: tally([d for d in all_defects if d.get("tercile") == t])
            for t in ("low", "mid", "high")
        }
        by_kind: dict[str, Any] = {}
        for kind in sorted({str(d.get("kind")) for d in all_defects}):
            by_kind[kind] = tally([d for d in all_defects if d.get("kind") == kind])
        by_zone: dict[str, Any] = {}
        for zone in sorted({str(r.get("zone")) for r in arm_rows}):
            zone_defects = [
                d
                for r in arm_rows
                if r.get("zone") == zone
                for d in (r.get("defects") or [])
            ]
            by_zone[zone] = tally(zone_defects)
        low_by_zone: dict[str, Any] = {}
        for zone in sorted({str(r.get("zone")) for r in arm_rows}):
            low_by_zone[zone] = tally(
                [
                    d
                    for r in arm_rows
                    if r.get("zone") == zone
                    for d in (r.get("defects") or [])
                    if d.get("tercile") == "low"
                ]
            )
        arms[arm] = {
            "runs": len(arm_rows),
            "pooled": tally(all_defects),
            "by_tercile": by_tercile,
            "by_kind": by_kind,
            "by_zone": by_zone,
            "low_by_zone": low_by_zone,
        }
    return arms


def paired_delta(
    rows: Sequence[Mapping[str, Any]],
    arm_a: str = ARM_CONTROL,
    arm_b: str = ARM_NUDGE,
) -> dict[str, Any]:
    """Paired per-defect delta between two arms.

    Pairing unit: (case_id, path, kind, repeat). Only pairs
    present in both arms count; unpaired defects are tallied.
    """

    def index(arm: str) -> dict[tuple, dict[str, Any]]:
        out: dict[tuple, dict[str, Any]] = {}
        for r in rows:
            if r.get("arm") != arm:
                continue
            for d in r.get("defects") or []:
                key = (r.get("case_id"), d.get("path"), d.get("kind"), r.get("repeat"))
                out[key] = d
        return out

    ia, ib = index(arm_a), index(arm_b)
    common = sorted(set(ia) & set(ib), key=repr)

    def counts(keys: Sequence[tuple]) -> dict[str, int]:
        both = sum(1 for k in keys if ia[k].get("found") and ib[k].get("found"))
        only_a = sum(1 for k in keys if ia[k].get("found") and not ib[k].get("found"))
        only_b = sum(1 for k in keys if ib[k].get("found") and not ia[k].get("found"))
        neither = sum(1 for k in keys if not ia[k].get("found") and not ib[k].get("found"))
        return {
            "pairs": len(keys),
            "both_found": both,
            "only_a": only_a,
            "only_b": only_b,
            "neither": neither,
        }

    low_keys = [k for k in common if ib[k].get("tercile") == "low"]
    return {
        "arm_a": arm_a,
        "arm_b": arm_b,
        "all": counts(common),
        "low_tercile": counts(low_keys),
        "unpaired_a": len(set(ia) - set(ib)),
        "unpaired_b": len(set(ib) - set(ia)),
    }


def nudge_compliance(rows: Sequence[Mapping[str, Any]]) -> dict[str, Any]:
    """Reconstructed nudge compliance (proxy — see module docstring).

    Eligible lane: in a fired Arm-C row, `rounds_run` reaches
    the earliest possible fire round (ceil(75% of max_rounds)).
    Compliant (proxy): such a lane with
    `examined_priority_count > 0`. Exact post-fire gains are
    unmeasurable from final counts; this proxy is an upper-
    bound-flavoured reconstruction and is labelled as such in
    every readout.
    """
    fired_runs = 0
    eligible = 0
    compliant = 0
    by_zone: dict[str, dict[str, int]] = {}
    for r in rows:
        if r.get("arm") != ARM_NUDGE or not r.get("nudge_fired"):
            continue
        fired_runs += 1
        zone_stats = by_zone.setdefault(
            str(r.get("zone")), {"fired_runs": 0, "eligible_lanes": 0, "compliant_proxy_lanes": 0}
        )
        zone_stats["fired_runs"] += 1
        budgets = r.get("budgets") or {}
        max_rounds = budgets.get("max_rounds") or 0
        if not max_rounds:
            continue
        threshold = -(-(75 * max_rounds) // 100)  # ceil(0.75 * max)
        for lane in r.get("lanes") or []:
            if (lane.get("rounds_run") or 0) >= threshold:
                eligible += 1
                zone_stats["eligible_lanes"] += 1
                if (lane.get("examined_priority_count") or 0) > 0:
                    compliant += 1
                    zone_stats["compliant_proxy_lanes"] += 1
    return {
        "method": (
            "reconstructed proxy: eligible = fired Arm-C lane with "
            "rounds_run >= ceil(0.75*max_rounds); compliant = "
            "examined_priority_count > 0 (exact post-fire gain "
            "unmeasurable from final counts)"
        ),
        "fired_runs": fired_runs,
        "eligible_lanes": eligible,
        "compliant_proxy_lanes": compliant,
        "compliance_proxy_rate": (compliant / eligible) if eligible else None,
        "by_zone": {
            zone: {
                **stats,
                "compliance_proxy_rate": (
                    stats["compliant_proxy_lanes"] / stats["eligible_lanes"]
                    if stats["eligible_lanes"]
                    else None
                ),
            }
            for zone, stats in sorted(by_zone.items())
        },
    }


def spend_aggregates(rows: Sequence[Mapping[str, Any]]) -> dict[str, Any]:
    """Per-arm counted spend (JSONL tokens) + billed-equivalent when joined."""
    arms: dict[str, Any] = {}
    for arm in ARM_ORDER_ALL:
        arm_rows = [r for r in rows if r.get("arm") == arm]
        if not arm_rows:
            continue
        totals = [
            (r.get("tokens") or {}).get("total_tokens") or 0 for r in arm_rows
        ]
        clean_lanes = sum(
            1
            for r in arm_rows
            for l in (r.get("lanes") or [])
            if l.get("break_reason") == "clean"
        )
        all_lanes = sum(len(r.get("lanes") or []) for r in arm_rows)
        billed_values = []
        billed_incomplete = 0
        for r in arm_rows:
            rec = r.get("capture_rec")
            if isinstance(rec, dict):
                value, incomplete, _n = billed_equivalent(rec)
                billed_values.append(value)
                billed_incomplete += incomplete
        entry: dict[str, Any] = {
            "runs": len(arm_rows),
            "counted_total_median": statistics.median(totals) if totals else None,
            "counted_total_mean": (sum(totals) / len(totals)) if totals else None,
            "counted_total_sum": sum(totals),
            "clean_lane_share": (clean_lanes / all_lanes) if all_lanes else None,
            "billed_equiv_runs": len(billed_values),
            "billed_equiv_incomplete_rows": billed_incomplete,
        }
        if billed_values:
            entry["billed_equiv_median"] = statistics.median(billed_values)
            entry["billed_equiv_sum"] = sum(billed_values)
        arms[arm] = entry
    return arms


def evaluate_criteria(
    rows: Sequence[Mapping[str, Any]],
    defects: Mapping[str, Any],
    paired: Mapping[str, Any],
    compliance: Mapping[str, Any],
    spend: Mapping[str, Any],
) -> dict[str, Any]:
    """J-B pass criteria (plan §5) as labelled provisional readouts.

    Synthetic lab evidence only: at GT1 N_real=0 these booleans
    are interim screening signals, never adoption certificates.
    """
    out: dict[str, Any] = {"label": "provisional (synthetic lab cohort; GT1 N_real=0)"}
    # Criterion 1: low-tercile miss in Arm C.
    c_def = (defects.get(ARM_NUDGE) or {}).get("by_tercile", {}).get("low") or {}
    miss_rate = c_def.get("miss_rate")
    miss_ci = c_def.get("miss_ci95") or [0.0, 1.0]
    paired_low = paired.get("low_tercile") or {}
    delta_pp = None
    if paired_low.get("pairs"):
        a_miss = (paired_low["only_b"] + paired_low["neither"]) / paired_low["pairs"]
        c_miss = (paired_low["only_a"] + paired_low["neither"]) / paired_low["pairs"]
        delta_pp = (c_miss - a_miss) * 100.0
    out["criterion_1_low_tercile_miss"] = {
        "arm_c_miss_rate": miss_rate,
        "arm_c_miss_ci95_upper": miss_ci[1] if len(miss_ci) > 1 else None,
        "paired_delta_pp_c_minus_a": delta_pp,
        "pass": bool(
            miss_rate is not None
            and miss_rate <= 0.10
            and miss_ci[1] <= 0.20
            and (delta_pp is None or delta_pp <= 5.0)
        ),
    }
    # Criterion 2: nudge compliance (proxy), stratified by
    # zone (B6 plan §6 freeze: never pool zones silently —
    # a pooled pass hiding a zero-examined Zone B fails).
    rate = compliance.get("compliance_proxy_rate")
    zone_rates = {
        zone: stats.get("compliance_proxy_rate")
        for zone, stats in (compliance.get("by_zone") or {}).items()
        if stats.get("eligible_lanes")
    }
    stratified_pass = bool(zone_rates) and all(
        r is not None and r >= 0.50 for r in zone_rates.values()
    )
    out["criterion_2_nudge_compliance_proxy"] = {
        "rate": rate,
        "eligible_lanes": compliance.get("eligible_lanes"),
        "by_zone_rates": zone_rates,
        "stratified_pass": stratified_pass,
        "pass": bool(rate is not None and rate >= 0.50 and stratified_pass),
    }
    # Criterion 3: thrash guardrails vs Arm A.
    spend_c = spend.get(ARM_NUDGE) or {}
    spend_a = spend.get(ARM_CONTROL) or {}
    clean_delta_pp = None
    if spend_c.get("clean_lane_share") is not None and spend_a.get("clean_lane_share") is not None:
        clean_delta_pp = abs(spend_c["clean_lane_share"] - spend_a["clean_lane_share"]) * 100.0
    med_c = spend_c.get("counted_total_median")
    med_a = spend_a.get("counted_total_median")
    spend_ratio = (med_c / med_a) if (med_c is not None and med_a) else None
    out["criterion_3_thrash"] = {
        "clean_share_delta_pp_vs_a": clean_delta_pp,
        "median_spend_ratio_c_over_a": spend_ratio,
        # Missing spend data is not a pass: criteria 1 and 2
        # already require their inputs, and a guardrail that
        # passes vacuously on an empty cohort certifies nothing.
        "pass": bool(
            clean_delta_pp is not None
            and clean_delta_pp <= 10.0
            and spend_ratio is not None
            and spend_ratio <= 1.15
        ),
    }
    # Criterion 4: honesty — zero sampled-but-clean postings (JSONL proxy:
    # sampled rows with zero findings).
    violations = sum(
        1
        for r in rows
        if (r.get("capture") or {}).get("sampled")
        and (r.get("findings") or 0) == 0
        and not r.get("error")
    )
    out["criterion_4_honesty"] = {
        "sampled_clean_postings_proxy": violations,
        "pass": violations == 0,
    }
    return out


def aggregate(
    rows: Sequence[Mapping[str, Any]],
) -> dict[str, Any]:
    scored = scored_rows(rows)
    defects = defect_aggregates(scored)
    paired = paired_delta(scored)
    compliance = nudge_compliance(scored)
    spend = spend_aggregates(scored)
    criteria = evaluate_criteria(scored, defects, paired, compliance, spend)
    return {
        "runs_total": len(rows),
        "error_rows": len(rows) - len(scored),
        "scored_runs": len(scored),
        "arms": defects,
        "paired_c_vs_a": paired,
        "nudge_compliance": compliance,
        "spend": spend,
        "criteria": criteria,
    }


def _fmt_rate(x: Any) -> str:
    return "-" if x is None else f"{x:.3f}"


def _fmt_num(x: Any) -> str:
    return "-" if x is None else f"{x:,.0f}"


def _fmt_counts(d: Mapping[str, Any]) -> str:
    return " ".join(f"{k}={v}" for k, v in d.items())


def render_markdown(
    summary: Mapping[str, Any],
    join_counts: Mapping[str, int] | None = None,
    unparseable: int = 0,
    off_schema: int = 0,
) -> str:
    lines: list[str] = []
    lines.append("# L2 lab soak aggregates (B4)")
    lines.append(
        f"runs: {summary.get('runs_total')} total, {summary.get('error_rows')} error rows, "
        f"{summary.get('scored_runs')} scored; unparseable JSONL lines: {unparseable}; "
        f"off-schema rows: {off_schema}"
    )
    if join_counts is not None:
        lines.append(
            "capture join: "
            + ", ".join(f"{k}={v}" for k, v in sorted(join_counts.items()))
        )
    lines.append("\n## Per-arm defect aggregates (pooled)")
    lines.append("| arm | runs | defects | found | missed | miss rate | miss 95% CI | severity misses |")
    lines.append("|---|---|---|---|---|---|---|---|")
    for arm, data in (summary.get("arms") or {}).items():
        pooled = data["pooled"]
        lo, hi = pooled["miss_ci95"]
        lines.append(
            f"| {arm} | {data['runs']} | {pooled['total']} | {pooled['found']} | "
            f"{pooled['missed']} | {_fmt_rate(pooled['miss_rate'])} | [{lo:.3f}, {hi:.3f}] | "
            f"{pooled['severity_misses']} |"
        )
    lines.append("\n## Low-tercile miss by arm (J-B criterion 1 inputs)")
    lines.append("| arm | low defects | missed | miss rate | miss 95% CI |")
    lines.append("|---|---|---|---|---|")
    for arm, data in (summary.get("arms") or {}).items():
        low = data["by_tercile"]["low"]
        lo, hi = low["miss_ci95"]
        lines.append(
            f"| {arm} | {low['total']} | {low['missed']} | {_fmt_rate(low['miss_rate'])} | [{lo:.3f}, {hi:.3f}] |"
        )
    lines.append("\n## Low-tercile miss by arm × zone")
    lines.append("| arm | zone | low defects | missed | miss rate | miss 95% CI |")
    lines.append("|---|---|---|---|---|---|")
    for arm, data in (summary.get("arms") or {}).items():
        for zone, low in (data.get("low_by_zone") or {}).items():
            lo, hi = low["miss_ci95"]
            lines.append(
                f"| {arm} | {zone} | {low['total']} | {low['missed']} | {_fmt_rate(low['miss_rate'])} | [{lo:.3f}, {hi:.3f}] |"
            )
    lines.append("\n## Paired delta (C vs A)")
    paired = summary.get("paired_c_vs_a") or {}
    lines.append(f"- all defects: {_fmt_counts(paired.get('all') or {})}")
    lines.append(f"- low tercile: {_fmt_counts(paired.get('low_tercile') or {})}")
    lines.append(
        f"- unpaired: A={paired.get('unpaired_a')} C={paired.get('unpaired_b')}"
    )
    comp = summary.get("nudge_compliance") or {}
    lines.append("\n## Nudge compliance (reconstructed proxy)")
    lines.append(f"- method: {comp.get('method')}")
    lines.append(
        f"- fired runs: {comp.get('fired_runs')}; eligible lanes: {comp.get('eligible_lanes')}; "
        f"compliant (proxy): {comp.get('compliant_proxy_lanes')}; "
        f"rate: {_fmt_rate(comp.get('compliance_proxy_rate'))}"
    )
    for zone, stats in (comp.get("by_zone") or {}).items():
        lines.append(
            f"- zone {zone}: fired runs {stats.get('fired_runs')}; "
            f"eligible lanes {stats.get('eligible_lanes')}; "
            f"compliant (proxy) {stats.get('compliant_proxy_lanes')}; "
            f"rate: {_fmt_rate(stats.get('compliance_proxy_rate'))}"
        )
    lines.append("\n## Spend per arm (counted JSONL totals; billed-equivalent when capture-joined)")
    lines.append("| arm | runs | counted median | counted sum | clean-lane share | billed-equiv median | billed-equiv sum |")
    lines.append("|---|---|---|---|---|---|---|")
    for arm, data in (summary.get("spend") or {}).items():
        lines.append(
            f"| {arm} | {data['runs']} | {data.get('counted_total_median')} | "
            f"{data.get('counted_total_sum')} | {_fmt_rate(data.get('clean_lane_share'))} | "
            f"{_fmt_num(data.get('billed_equiv_median'))} | {_fmt_num(data.get('billed_equiv_sum'))} |"
        )
    lines.append("\n## J-B criteria (provisional synthetic readouts)")
    criteria = summary.get("criteria") or {}
    lines.append(f"- label: {criteria.get('label')}")
    c1 = criteria.get("criterion_1_low_tercile_miss") or {}
    lines.append(
        f"- criterion 1 low-tercile miss: C miss rate {_fmt_rate(c1.get('arm_c_miss_rate'))}, "
        f"95% upper {_fmt_rate(c1.get('arm_c_miss_ci95_upper'))}, "
        f"paired delta {_fmt_rate(c1.get('paired_delta_pp_c_minus_a'))}pt — "
        f"{'PASS' if c1.get('pass') else 'FAIL'}"
    )
    c2 = criteria.get("criterion_2_nudge_compliance_proxy") or {}
    zone_rates = ", ".join(
        f"{zone}={_fmt_rate(rate)}" for zone, rate in (c2.get("by_zone_rates") or {}).items()
    ) or "-"
    lines.append(
        f"- criterion 2 nudge compliance (proxy): rate {_fmt_rate(c2.get('rate'))} "
        f"by zone [{zone_rates}], eligible lanes {c2.get('eligible_lanes')} — "
        f"{'PASS' if c2.get('pass') else 'FAIL'}"
    )
    c3 = criteria.get("criterion_3_thrash") or {}
    lines.append(
        f"- criterion 3 thrash: clean-share delta {_fmt_rate(c3.get('clean_share_delta_pp_vs_a'))}pt, "
        f"median spend ratio C/A {_fmt_rate(c3.get('median_spend_ratio_c_over_a'))} — "
        f"{'PASS' if c3.get('pass') else 'FAIL'}"
    )
    c4 = criteria.get("criterion_4_honesty") or {}
    lines.append(
        f"- criterion 4 honesty: sampled-clean postings (proxy) "
        f"{c4.get('sampled_clean_postings_proxy')} — {'PASS' if c4.get('pass') else 'FAIL'}"
    )
    return "\n".join(lines) + "\n"


def parse_args(
    argv: Sequence[str], env: Mapping[str, str]
) -> tuple[list[str], str | None]:
    """Parse `[JSONL ...] [--capture-dir DIR]`; default out from env/cwd."""
    paths: list[str] = []
    capture_dir: str | None = None
    i = 0
    argv = list(argv)
    while i < len(argv):
        tok = argv[i]
        if tok == "--capture-dir" and i + 1 < len(argv):
            capture_dir = argv[i + 1]
            i += 2
            continue
        paths.append(tok)
        i += 1
    if not paths:
        paths = [env.get("CADUCEUS_LAB_SOAK_OUT", "lab-soak-runs.jsonl")]
    return paths, capture_dir


def main(
    argv: Sequence[str] | None = None,
    env: Mapping[str, str] | None = None,
) -> None:
    argv = list(sys.argv[1:] if argv is None else argv)
    env = os.environ if env is None else env
    paths, capture_dir = parse_args(argv, env)
    rows, unparseable, off_schema = load_jsonl(paths)
    join_counts: dict[str, int] | None = None
    if capture_dir:
        captures, _unparseable_cap = load_captures(capture_dir)
        join_counts = join_captures(rows, captures)
    summary = aggregate(rows)
    print(render_markdown(summary, join_counts, unparseable, off_schema), end="")


if __name__ == "__main__":
    main()
