#!/usr/bin/env python3
"""Score a frozen Caduceus eval run against the fixture ground truth.

Stdlib only: no subprocess, no network, no Caduceus invocation. This script
consumes JSON files produced out-of-band (capture-only scans labelled blind,
see tests/eval/fixture/eval-set.md) and emits metrics. It must never be
pointed at a live daemon by accident.

Inputs
------
Ground truth (--ground-truth), frozen with the eval set:
  {"eval_set_version": "2026-12-28-v1",
   "prs": [{"pr": 613, "stratum": "bug", "stress": false,
            "defects": [{"id": "613-D1", "status": "historical",
                         "primary": true}]},
           {"pr": 722, "stratum": "clean", "stress": false, "defects": []}]}

Defect "status" is "historical", "planted", or "proposed-not-planted".
Only historical and planted defects enter recall populations;
proposed-not-planted seeded defects are counted separately and any finding
claiming to match one is a validation error (nothing was planted, so a
"hit" can only be labelling leakage).

Findings (--findings), one entry per eval PR scanned, labels added AFTER
blind labelling (Lane 4 taxonomy; raters never see confidence/band):
  {"run": {"eval_set_version": "2026-12-28-v1", "caduceus_sha": "...",
           "finder_model": "...", "verifier_model": "...",
           "prompt_hash": "...", "config_hash": "..."},
   "prs": [{"pr": 613, "cost_usd": 1.23, "latency_s": 420,
            "finder_candidates": 9, "verifier_killed": 4,
            "findings": [
              {"id": "f1", "confidence": 82, "gate_action": "persist",
               "label": "true_defect", "matched_defect_id": "613-D1"},
              {"id": "f2", "confidence": 90, "gate_action": "drop",
               "label": "false_positive", "matched_defect_id": null}]}]}

gate_action ("persist" | "drop") is authoritative for the posted/dropped
split. The confidence < 40 rule applies only to legacy inputs without a
gate_action, mirroring the production gate (drop < 40, high >= 70).

Metrics: material and claim-truth precision (overall and by band), recall
over planted/historical defects (primary and grade-C sensitivity), FP per
PR, verifier kill rate, cost per scan / true finding / recalled defect,
latency mean/median/p90. Proportions carry Wilson 95% CIs.

Paired mode (--baseline) diffs a candidate run against a baseline run over
the same ground truth and eval_set_version: per-defect gained/lost flips,
metric deltas, and a stress (stress=true) vs standard breakdown. The
fixture detects regressions; it never certifies an absolute number.

Usage:
  python3 score_eval.py --ground-truth gt.json --findings run.json
  python3 score_eval.py --ground-truth gt.json --baseline base.json \
      --findings cand.json --markdown
  python3 score_eval.py --ground-truth gt.json --findings run.json --json
  python3 score_eval.py --example          # synthetic smoke test, no files
"""
import argparse
import json
import math
import re
import statistics
import sys
from collections import Counter, defaultdict
from fractions import Fraction

LABELS = {"true_defect", "false_positive", "style_or_nit",
          "unverifiable_from_diff"}
GATE_ACTIONS = {"persist", "drop"}
UNPLANTED_STATUS = "proposed-not-planted"
# Paired-fail thresholds (used only with --fail-on-regression): precision
# moves inside these bands are sampling noise at this fixture size.
REGRESSION_MATERIAL_PP = 5.0
REGRESSION_FP_PER_PR = 0.25


def wilson(k, n, z=1.959964):
    """Wilson score interval for k/n; (None, None, None) when n == 0."""
    if n == 0:
        return None, None, None
    p = k / n
    denom = 1 + z * z / n
    centre = (p + z * z / (2 * n)) / denom
    half = z * math.sqrt(p * (1 - p) / n + z * z / (4 * n * n)) / denom
    return p, max(0.0, centre - half), min(1.0, centre + half)


def band(confidence):
    if confidence is None:
        return "unknown"
    if confidence >= 70:
        return "high>=70"
    if confidence >= 40:
        return "mid40-69"
    return "dropped<40"


def fmt_prop(k, n):
    p, lo, hi = wilson(k, n)
    if p is None:
        return f"{k}/{n} (n/a)"
    return f"{k}/{n} = {p:.1%} [95% CI {lo:.1%}-{hi:.1%}]"


def fmt_per_pr(count, prs):
    return f"{count}/{prs} = {count / prs:.2f}" if prs else f"{count}/{prs} (n/a)"


def fmt_per_pr_delta(row):
    delta = row["delta_per_pr"]
    return f"{delta:+.4g}/PR" if delta is not None else "n/a"


def fmt_per_pr_pair(row):
    return (f"{fmt_per_pr(*row['baseline'])} -> {fmt_per_pr(*row['candidate'])} "
            f"({fmt_per_pr_delta(row)})")


def fmt_usd(value):
    return "n/a" if value is None else f"${value:.2f}"


def is_dropped(f):
    # gate_action is authoritative; the <40 rule is the legacy fallback for
    # inputs recorded before the gate action was captured.
    action = f.get("gate_action")
    if action is not None:
        return action == "drop"
    confidence = f.get("confidence")
    return confidence is not None and confidence < 40


def _num_or_none(value):
    if value is None or isinstance(value, bool) or \
            not isinstance(value, (int, float)):
        return None
    return value


# The frozen v1 JSON predates a repository field.
FIXTURE_REPOSITORY = "jrpbuilds/caduceus"
RUN_FIELDS = ("repository", "caduceus_sha", "engine_version", "system_template_sha256",
              "config_hash", "finder_model", "verifier_model", "endpoint_id", "prompt_hash")


def provenance(run):
    if run.get("synthetic_smoke") is True:
        return "synthetic"
    return run.get("provenance", "unverified")


def planted_patch(pr):
    return next((d for d in pr.get("defects", []) if d.get("status") == "planted"), None)


def patch_errors(entry, scan):
    pr, frozen = entry["pr"], entry.get("head_sha")
    patch = planted_patch(entry)
    errors = []
    if (not patch or not patch.get("patch_file")
            or not re.fullmatch("[0-9a-f]{64}", patch.get("patch_sha256") or "")
            or scan.get("patch_sha256") != patch["patch_sha256"]):
        errors.append(f"PR {pr}: patch_sha256 does not match a planted defect")
    if not frozen or scan.get("frozen_head_sha") != frozen:
        errors.append(f"PR {pr}: frozen_head_sha mismatch")
    if not scan.get("head_sha") or scan["head_sha"] == frozen:
        errors.append(f"PR {pr}: expected a distinct patched head_sha")
    return errors


def identity_errors(gt, run):
    # Check supplied evidence even on diagnostic exports. Only a complete run may
    # claim verification, and the scorer checks it again after blind labelling.
    meta = run.get("run") or {}
    verified = provenance(meta) == "verified"
    errors = []
    if "provenance" in meta and meta["provenance"] not in ("verified", "unverified"):
        errors.append("invalid run provenance")
    if "provenance" in meta and meta.get("synthetic_smoke"):
        errors.append("synthetic smoke cannot claim capture provenance")
    if "provenance" in meta:
        for field in RUN_FIELDS:
            value = meta.get(field)
            if value is None and not verified:
                continue
            if not isinstance(value, str) or not value.strip():
                errors.append(f"missing or invalid {field}")
            elif field in ("caduceus_sha", "system_template_sha256", "config_hash",
                           "prompt_hash") and not re.fullmatch("[0-9a-f]{64}", value):
                errors.append(f"invalid SHA-256 for {field}")
    if gt is None:
        return errors
    repository = gt.get("repository", FIXTURE_REPOSITORY)
    if meta.get("repository") is not None and meta["repository"] != repository:
        errors.append(f"repository mismatch: expected {repository!r}")
    fixture = {e["pr"]: e for e in gt["prs"]}
    for scan in run.get("prs", []):
        pr = scan.get("pr")
        if verified and (not isinstance(scan.get("run_id"), str) or not scan["run_id"].strip()):
            errors.append(f"PR {pr}: missing run_id")
        if pr not in fixture:
            continue
        frozen = fixture[pr].get("head_sha")
        head = scan.get("head_sha")
        patch = planted_patch(fixture[pr])
        if scan.get("patch_sha256") is not None or scan.get("frozen_head_sha") is not None:
            errors.extend(patch_errors(fixture[pr], scan))
        else:
            if head is not None and head != frozen:
                errors.append(f"PR {pr}: head_sha mismatch")
            if verified and patch:
                errors.append(f"PR {pr}: missing patch_sha256 for {patch['id']}")
        if verified or head is not None:
            for field, sha in (("head_sha", head), ("frozen head_sha", frozen)):
                if not isinstance(sha, str) or not re.fullmatch("[0-9a-f]{40}", sha):
                    errors.append(f"PR {pr}: missing or invalid {field}")
    return errors


def validate(gt, run):
    errors = identity_errors(gt, run)
    gt_version = gt.get("eval_set_version")
    run_version = (run.get("run") or {}).get("eval_set_version")
    if not isinstance(gt_version, str) or not gt_version.strip():
        errors.append("ground truth eval_set_version missing")
    elif not run_version:
        errors.append(f"run eval_set_version missing: ground truth is "
                      f"{gt_version!r}; every scored run must name the "
                      f"frozen set it was produced under")
    elif run_version != gt_version:
        errors.append(f"eval_set_version mismatch: ground truth "
                      f"{gt_version!r} vs run {run_version!r} -- "
                      f"refusing to compare unlike sets")
    defect_owner = {}
    unplanted = set()
    gt_prs = set()
    for entry in gt.get("prs", []):
        pr = entry.get("pr")
        if pr in gt_prs:
            errors.append(f"duplicate PR {pr!r} in ground truth")
        gt_prs.add(pr)
        for d in entry.get("defects", []):
            if d["id"] in defect_owner:
                errors.append(f"duplicate defect id {d['id']!r}")
            defect_owner[d["id"]] = pr
            if d.get("status") == UNPLANTED_STATUS:
                unplanted.add(d["id"])
        if entry.get("stratum") == "clean" and entry.get("defects"):
            errors.append(f"PR {pr}: stratum clean but defects listed")
    seen_run_prs = set()
    for entry in run.get("prs", []):
        pr = entry.get("pr")
        if pr in seen_run_prs:
            errors.append(f"duplicate PR {pr!r} in run findings")
        seen_run_prs.add(pr)
        if pr not in gt_prs:
            errors.append(f"findings for PR {pr} not in ground truth")
        candidates = entry.get("finder_candidates")
        killed = entry.get("verifier_killed")
        for name, value in (("finder_candidates", candidates),
                            ("verifier_killed", killed)):
            if value is not None and (isinstance(value, bool)
                                      or not isinstance(value, int)
                                      or value < 0):
                errors.append(f"PR {pr}: {name} {value!r} must be a "
                              f"non-negative integer")
        if candidates is not None and killed is not None and killed > candidates:
            errors.append(f"PR {pr}: verifier_killed {killed} exceeds "
                          f"finder_candidates {candidates}")
        for name, value in (("cost_usd", entry.get("cost_usd")),
                            ("latency_s", entry.get("latency_s"))):
            checked = _num_or_none(value)
            if value is not None and (checked is None or checked < 0):
                errors.append(f"PR {pr}: {name} {value!r} must be a "
                              f"non-negative number")
        for f in entry.get("findings", []):
            fid = f.get("id")
            if f.get("label") not in LABELS:
                errors.append(f"PR {pr} finding {fid}: label {f.get('label')!r} "
                              f"not in {sorted(LABELS)} (unlabelled findings "
                              f"must be labelled blind first)")
            action = f.get("gate_action")
            if action is not None and action not in GATE_ACTIONS:
                errors.append(f"PR {pr} finding {fid}: gate_action "
                              f"{action!r} not in {sorted(GATE_ACTIONS)}")
            confidence = f.get("confidence")
            if confidence is not None and (
                    isinstance(confidence, bool)
                    or not isinstance(confidence, (int, float))
                    or not 0 <= confidence <= 100):
                errors.append(f"PR {pr} finding {fid}: confidence "
                              f"{confidence!r} must be a number in 0..=100")
            mid = f.get("matched_defect_id")
            if mid is not None:
                if f.get("label") != "true_defect":
                    errors.append(f"PR {pr} finding {fid}: matched_defect_id "
                                  f"{mid!r} set but label is "
                                  f"{f.get('label')!r}, not true_defect")
                elif mid not in defect_owner:
                    errors.append(f"PR {pr} finding {fid}: matched_defect_id "
                                  f"{mid!r} unknown")
                elif defect_owner[mid] != pr:
                    errors.append(f"PR {pr} finding {fid}: defect {mid!r} "
                                  f"belongs to PR {defect_owner[mid]}")
                elif mid in unplanted:
                    errors.append(f"PR {pr} finding {fid}: matched_defect_id "
                                  f"{mid!r} references an unplanted seeded "
                                  f"defect (status {UNPLANTED_STATUS!r})")
    missing = gt_prs - seen_run_prs
    if missing:
        errors.append(f"eval PRs with no scan entry (count as missed, do not "
                      f"silently drop): {sorted(missing)}")
    return errors


def score(gt, run):
    stratum_by_pr = {e["pr"]: e.get("stratum", "?") for e in gt["prs"]}
    stress_by_pr = {e["pr"]: bool(e.get("stress")) for e in gt["prs"]}
    defect_ids_by_pr = {e["pr"]: [d["id"] for d in e.get("defects", [])
                                  if d.get("status") != UNPLANTED_STATUS]
                        for e in gt["prs"]}
    all_defects = [d for ids in defect_ids_by_pr.values() for d in ids]
    # Primary recall excludes evidence-grade-C defects ("primary": false):
    # defect real but arguably not in / not fairly visible from the PR diff.
    primary_defects = [d["id"] for e in gt["prs"] for d in e.get("defects", [])
                       if d.get("primary", True)
                       and d.get("status") != UNPLANTED_STATUS]
    unplanted_seeded = [d["id"] for e in gt["prs"] for d in e.get("defects", [])
                        if d.get("status") == UNPLANTED_STATUS]

    posted, dropped = [], []
    recalled, recalled_high = set(), set()
    costs, latencies = [], []
    finder_total = killed_total = 0
    by_stratum = defaultdict(Counter)
    by_stress = {False: Counter(), True: Counter()}
    group_prs = {False: [], True: []}

    for entry in run["prs"]:
        pr = entry["pr"]
        group = stress_by_pr[pr]
        group_prs[group].append(pr)
        if entry.get("cost_usd") is not None:
            costs.append(entry["cost_usd"])
        if entry.get("latency_s") is not None:
            latencies.append(entry["latency_s"])
        finder_total += entry.get("finder_candidates") or 0
        killed_total += entry.get("verifier_killed") or 0
        for f in entry.get("findings", []):
            f = dict(f, pr=pr, band=band(f.get("confidence")))
            if is_dropped(f):
                dropped.append(f)
                continue
            posted.append(f)
            by_stratum[stratum_by_pr[pr]][f["label"]] += 1
            by_stress[group][f["label"]] += 1
            if f["label"] == "true_defect" and f.get("matched_defect_id"):
                recalled.add(f["matched_defect_id"])
                if f["band"] == "high>=70":
                    recalled_high.add(f["matched_defect_id"])

    def precision(findings):
        decided = [f for f in findings if f["label"] != "unverifiable_from_diff"]
        true_d = sum(f["label"] == "true_defect" for f in decided)
        claim = sum(f["label"] in ("true_defect", "style_or_nit") for f in decided)
        return {"material": (true_d, len(decided)),
                "claim_truth": (claim, len(decided)),
                "unverifiable": len(findings) - len(decided),
                "total": len(findings)}

    bands = {}
    # "low<40" is the bucket for findings the gate persisted below the drop
    # band; keeping it as a band line makes the band buckets reconcile with
    # precision_overall exactly.
    for name, source in (("high>=70", "high>=70"), ("mid40-69", "mid40-69"),
                         ("low<40", "dropped<40"), ("unknown", "unknown")):
        subset = [f for f in posted if f["band"] == source]
        if subset:
            bands[name] = precision(subset)

    recalled_primary = recalled & set(primary_defects)
    true_findings = sum(f["label"] == "true_defect" for f in posted)
    total_cost = sum(costs) if costs else None
    lat = sorted(latencies)

    def per_pr_counts(counts, n_prs):
        fp = counts["false_positive"]
        return {"fp_per_pr": (fp, n_prs),
                "fp_plus_nit_per_pr": (fp + counts["style_or_nit"], n_prs)}

    def stress_block(group):
        defects = [d for ids, flag in
                   ((defect_ids_by_pr[pr], stress_by_pr[pr]) for pr in gt_prs_ordered)
                   if flag == group for d in ids]
        primary_g = [d for d in primary_defects if d in set(defects)]
        counts = by_stress[group]
        decided_g = sum(n for lbl, n in counts.items()
                        if lbl != "unverifiable_from_diff")
        n_prs = len(group_prs[group])
        return {
            "prs": n_prs,
            "material_precision": (counts["true_defect"], decided_g),
            **per_pr_counts(counts, n_prs),
            "recall": (len(recalled & set(primary_g)), len(primary_g)),
        }

    gt_prs_ordered = [e["pr"] for e in gt["prs"]]
    result = {
        "run": dict(run["run"], provenance=provenance(run["run"])),
        "eval_prs": len(gt["prs"]),
        "scanned_prs": len(run["prs"]),
        "posted_findings": len(posted),
        "dropped_findings": len(dropped),
        "precision_overall": precision(posted),
        "precision_by_band": bands,
        "labels_by_stratum": {k: dict(v) for k, v in sorted(by_stratum.items())},
        "recall": (len(recalled_primary), len(primary_defects)),
        "recall_all_defects_incl_grade_c": (len(recalled), len(all_defects)),
        "recall_high_band_only": (len(recalled_high & set(primary_defects)),
                                  len(primary_defects)),
        "missed_defects": sorted(set(primary_defects) - recalled),
        "recalled_primary": sorted(recalled_primary),
        "unplanted_seeded_defects": len(unplanted_seeded),
        "unplanted_seeded_ids": sorted(unplanted_seeded),
        **per_pr_counts(by_stress[False] + by_stress[True], len(run["prs"])),
        "verifier_kill_rate": (killed_total, finder_total),
        "cost_usd_total": total_cost,
        "cost_per_scan_usd": (total_cost / len(costs)) if costs else None,
        "cost_per_true_finding_usd": ((total_cost / true_findings)
                                      if total_cost is not None and true_findings
                                      else None),
        "cost_per_recalled_defect_usd": ((total_cost / len(recalled_primary))
                                         if total_cost is not None
                                         and recalled_primary else None),
        "latency_s": {
            "n": len(lat),
            "mean": statistics.mean(lat) if lat else None,
            "median": statistics.median(lat) if lat else None,
            # nearest-rank p90; with ~40 PRs this is indicative only
            "p90": lat[max(0, math.ceil(0.9 * len(lat)) - 1)] if lat else None,
        },
        "by_stress": {"standard": stress_block(False),
                      "stress": stress_block(True)},
    }
    return result


def render(r):
    lines = []
    run = r["run"]
    lines.append("Caduceus frozen eval score (regression fixture)")
    lines.append(f"  provenance {run['provenance']} | "
                 f"eval set {run.get('eval_set_version', '?')} | "
                 f"caduceus {run.get('caduceus_sha', '?')} | "
                 f"finder {run.get('finder_model', '?')} | "
                 f"verifier {run.get('verifier_model', '?')}")
    lines.append(f"  PRs scanned {r['scanned_prs']}/{r['eval_prs']} | "
                 f"posted findings {r['posted_findings']} | dropped "
                 f"{r['dropped_findings']} (dropped excluded from precision)")
    p = r["precision_overall"]
    lines.append(f"Material precision (true_defect/decided): "
                 f"{fmt_prop(*p['material'])}")
    lines.append(f"Claim-truth precision (+nits):            "
                 f"{fmt_prop(*p['claim_truth'])}")
    if p["total"]:
        lines.append(f"Unverifiable rate: {fmt_prop(p['unverifiable'], p['total'])}"
                     + ("  <-- >15%: fix evidence package (Lane 4)"
                        if p["unverifiable"] / p["total"] > 0.15 else ""))
    for name, bp in r["precision_by_band"].items():
        lines.append(f"  band {name:9s} material {fmt_prop(*bp['material'])} | "
                     f"claim-truth {fmt_prop(*bp['claim_truth'])}")
    for stratum, counts in r["labels_by_stratum"].items():
        lines.append(f"  stratum {stratum:7s} {dict(counts)}")
    lines.append(f"Recall primary (planted + historical, grade A/B): "
                 f"{fmt_prop(*r['recall'])}")
    lines.append(f"Recall incl. grade-C defects:        "
                 f"{fmt_prop(*r['recall_all_defects_incl_grade_c'])}")
    lines.append(f"Recall at high band only:            "
                 f"{fmt_prop(*r['recall_high_band_only'])}")
    if r["missed_defects"]:
        lines.append(f"  missed: {', '.join(r['missed_defects'])}")
    if r["unplanted_seeded_defects"]:
        lines.append(f"Unplanted seeded defects (excluded from recall): "
                     f"{r['unplanted_seeded_defects']} "
                     f"[{', '.join(r['unplanted_seeded_ids'])}]")
    for name, key in (("Standard PRs (stress=false)", "standard"),
                      ("Stress PRs  (stress=true) ", "stress")):
        block = r["by_stress"][key]
        mat = block["material_precision"]
        lines.append(f"  {name}: {block['prs']} PRs | material "
                     f"{fmt_prop(*mat)} | FP/PR {fmt_per_pr(*block['fp_per_pr'])} | "
                     f"FP+nit/PR {fmt_per_pr(*block['fp_plus_nit_per_pr'])} | "
                     f"recall {fmt_prop(*block['recall'])}")
    lines.append(f"False positives per PR: {fmt_per_pr(*r['fp_per_pr'])}")
    lines.append(f"FP+nit per PR:          {fmt_per_pr(*r['fp_plus_nit_per_pr'])}")
    lines.append(f"Verifier kill rate: {fmt_prop(*r['verifier_kill_rate'])}")
    if r["cost_usd_total"] is not None:
        lines.append(f"Cost: total {fmt_usd(r['cost_usd_total'])} | per scan "
                     f"{fmt_usd(r['cost_per_scan_usd'])} | per true finding "
                     f"{fmt_usd(r['cost_per_true_finding_usd'])}"
                     " | per recalled defect "
                     f"{fmt_usd(r['cost_per_recalled_defect_usd'])}")
    lat = r["latency_s"]
    if lat["n"]:
        lines.append(f"Latency s: mean {lat['mean']:.0f} median {lat['median']:.0f} "
                     f"p90 {lat['p90']:.0f} (n={lat['n']})")
    lines.append("Note: CIs are Wilson 95%. Recall CI on this fixture is "
                 "roughly +/-20pts: the set detects regressions, it does not "
                 "certify an absolute precision/recall number.")
    return "\n".join(lines)


def rate(k, n):
    return (k / n) if n else None


def per_pr_delta(base, cand):
    if not base[1] or not cand[1]:
        return None
    # Subtract before rounding so an exact +0.25 cannot trip the strict threshold.
    return float(Fraction(*cand) - Fraction(*base))


def compare(gt, base, cand):
    gt_version = gt.get("eval_set_version")
    base_version = (base.get("run") or {}).get("eval_set_version")
    cand_version = (cand.get("run") or {}).get("eval_set_version")
    if base_version != cand_version or \
            (gt_version and base_version != gt_version):
        raise SystemExit(
            f"eval_set_version mismatch in paired diff: ground truth "
            f"{gt_version!r}, baseline {base_version!r}, candidate "
            f"{cand_version!r} -- paired comparison requires one frozen set")

    source = provenance(base.get("run") or {})
    if source not in ("verified", "synthetic") or provenance(cand.get("run") or {}) != source:
        raise SystemExit("paired provenance requires two verified runs or two synthetic smokes")
    errors = validate(gt, base) + validate(gt, cand)
    if errors:
        raise SystemExit("; ".join(errors))
    base_r = score(gt, base)
    cand_r = score(gt, cand)
    base_recalled = set(base_r["recalled_primary"])
    cand_recalled = set(cand_r["recalled_primary"])
    gained = sorted(cand_recalled - base_recalled)
    lost = sorted(base_recalled - cand_recalled)

    def prop_delta(kn_base, kn_cand):
        kb, nb = kn_base
        kc, nc = kn_cand
        rb, rc = rate(kb, nb), rate(kc, nc)
        return {"baseline": [kb, nb], "candidate": [kc, nc],
                "baseline_rate": rb, "candidate_rate": rc,
                "delta_pp": (None if rb is None or rc is None
                             else 100.0 * (rc - rb))}

    def count_deltas(b, c):
        rows = {}
        for key in ("fp_per_pr", "fp_plus_nit_per_pr"):
            base_pair, cand_pair = b[key], c[key]
            rows[key] = {"baseline": list(base_pair), "candidate": list(cand_pair),
                         "baseline_rate": rate(*base_pair),
                         "candidate_rate": rate(*cand_pair),
                         "delta_per_pr": per_pr_delta(base_pair, cand_pair)}
        return rows

    def scalar_delta(metric, pct=False):
        b, c = base_r[metric], cand_r[metric]
        out = {"baseline": b, "candidate": c,
               "delta": (None if b is None or c is None else c - b)}
        if pct and out["delta"] is not None and b:
            out["delta_pct"] = 100.0 * out["delta"] / b
        return out

    def latency_median_delta():
        b = base_r["latency_s"]["median"]
        c = cand_r["latency_s"]["median"]
        return {"baseline": b, "candidate": c,
                "delta": (None if b is None or c is None else c - b)}

    def stress_delta(key):
        bs, cs = base_r["by_stress"][key], cand_r["by_stress"][key]
        return {"prs": [bs["prs"], cs["prs"]],
                "material_precision": prop_delta(bs["material_precision"],
                                                 cs["material_precision"]),
                **count_deltas(bs, cs),
                "recall": prop_delta(bs["recall"], cs["recall"])}

    comparison = {
        "eval_set_version": gt_version,
        "baseline": base_r["run"],
        "candidate": cand_r["run"],
        "primary_defects": base_r["recall"][1],
        "recall": prop_delta(base_r["recall"], cand_r["recall"]),
        "gained_defects": gained,
        "lost_defects": lost,
        "material_precision": prop_delta(base_r["precision_overall"]["material"],
                                         cand_r["precision_overall"]["material"]),
        "claim_truth_precision": prop_delta(
            base_r["precision_overall"]["claim_truth"],
            cand_r["precision_overall"]["claim_truth"]),
        **count_deltas(base_r, cand_r),
        "verifier_kill_rate": prop_delta(base_r["verifier_kill_rate"],
                                         cand_r["verifier_kill_rate"]),
        "cost_per_scan_usd": scalar_delta("cost_per_scan_usd", pct=True),
        "latency_median_s": latency_median_delta(),
        "by_stress": {"standard": stress_delta("standard"),
                      "stress": stress_delta("stress")},
        "regression_flags": regression_flags(base_r, cand_r),
    }
    return comparison


def regression_flags(base_r, cand_r):
    flags = []
    base_rec, cand_rec = base_r["recall"][0], cand_r["recall"][0]
    if cand_rec < base_rec:
        flags.append(f"primary recall dropped: {base_rec} -> {cand_rec} "
                     f"(of {base_r['recall'][1]})")
    bm = base_r["precision_overall"]["material"]
    cm = cand_r["precision_overall"]["material"]
    base_mat, cand_mat = rate(*bm), rate(*cm)
    if base_mat is not None and cand_mat is not None and \
            100.0 * (base_mat - cand_mat) > REGRESSION_MATERIAL_PP:
        flags.append(f"material precision dropped >{REGRESSION_MATERIAL_PP:g}pp: "
                     f"{base_mat:.1%} -> {cand_mat:.1%}")
    delta = per_pr_delta(base_r["fp_per_pr"], cand_r["fp_per_pr"])
    if delta is not None and delta > REGRESSION_FP_PER_PR:
        base_fp = rate(*base_r["fp_per_pr"])
        cand_fp = rate(*cand_r["fp_per_pr"])
        flags.append(f"FP/PR increased >{REGRESSION_FP_PER_PR:g}: "
                     f"{base_fp:.4g} -> {cand_fp:.4g}")
    return flags


def render_compare_markdown(c):
    def prop_cell(kn):
        k, n = kn
        r = rate(k, n)
        return f"{k}/{n} ({r:.1%})" if r is not None else f"{k}/{n} (n/a)"

    def delta_cell(d):
        return f"{d:+.1f}pp" if d is not None else "n/a"

    def count_row(label, row):
        return (f"| {label} | {fmt_per_pr(*row['baseline'])} | "
                f"{fmt_per_pr(*row['candidate'])} | {fmt_per_pr_delta(row)} |")

    def usd_cell(row):
        b, c = row["baseline"], row["candidate"]
        delta = row["delta"]
        if delta is None:
            return f"{fmt_usd(b)} -> {fmt_usd(c)}"
        pct = (f", {row['delta_pct']:+.1f}%"
               if row.get("delta_pct") is not None else "")
        return f"{fmt_usd(b)} -> {fmt_usd(c)} ({delta:+.2f}{pct})"

    def sec_cell(row):
        b, c = row["baseline"], row["candidate"]
        return (f"{b:.0f}s -> {c:.0f}s ({row['delta']:+.0f})"
                if row["delta"] is not None else f"{b} -> {c}")

    rec = c["recall"]
    mat = c["material_precision"]
    claim = c["claim_truth_precision"]
    kill = c["verifier_kill_rate"]
    lines = [
        "## Eval fixture paired diff",
        "",
        "Zero-spend regression fixture smoke diff: this is a paired "
        "regression check against the frozen fixture, **not** an accuracy "
        "certification and not a repeat of the retired G0-G6 gates.",
        "",
        f"provenance `{c['baseline']['provenance']}` | eval set `{c['eval_set_version']}` | "
        f"caduceus `{c['baseline'].get('caduceus_sha', '?')}` -> "
        f"`{c['candidate'].get('caduceus_sha', '?')}` | "
        f"primary defects {c['primary_defects']}",
        "",
        "| Metric | Baseline | Candidate | Delta |",
        "|---|---|---|---|",
        f"| Primary recall | {prop_cell(rec['baseline'])} | "
        f"{prop_cell(rec['candidate'])} | "
        f"{rec['candidate'][0] - rec['baseline'][0]:+d} defects |",
        f"| Material precision | {prop_cell(mat['baseline'])} | "
        f"{prop_cell(mat['candidate'])} | {delta_cell(mat['delta_pp'])} |",
        f"| Claim-truth precision | {prop_cell(claim['baseline'])} | "
        f"{prop_cell(claim['candidate'])} | {delta_cell(claim['delta_pp'])} |",
        count_row("FP/PR", c["fp_per_pr"]),
        count_row("FP+nit/PR", c["fp_plus_nit_per_pr"]),
        f"| Verifier kill rate | {prop_cell(kill['baseline'])} | "
        f"{prop_cell(kill['candidate'])} | {delta_cell(kill['delta_pp'])} |",
        f"| Cost per scan | {usd_cell(c['cost_per_scan_usd'])} | | |",
        f"| Latency median | {sec_cell(c['latency_median_s'])} | | |",
        "",
    ]
    for key, label in (("standard", "Standard (stress=false)"),
                       ("stress", "Stress (stress=true)")):
        block = c["by_stress"][key]
        lines.append(f"**{label}** ({block['prs'][0]} -> {block['prs'][1]} "
                     "PRs): material "
                     f"{prop_cell(block['material_precision']['baseline'])} -> "
                     f"{prop_cell(block['material_precision']['candidate'])} "
                     f"({delta_cell(block['material_precision']['delta_pp'])}) | "
                     f"FP/PR {fmt_per_pr_pair(block['fp_per_pr'])} | "
                     f"FP+nit/PR {fmt_per_pr_pair(block['fp_plus_nit_per_pr'])} | "
                     f"recall {prop_cell(block['recall']['baseline'])} -> "
                     f"{prop_cell(block['recall']['candidate'])}")
        lines.append("")
    if c["gained_defects"]:
        lines.append(f"Gained: {', '.join(c['gained_defects'])}")
    if c["lost_defects"]:
        lines.append(f"Lost: {', '.join(c['lost_defects'])}")
    if not c["gained_defects"] and not c["lost_defects"]:
        lines.append("No primary-defect recall flips.")
    flags = c["regression_flags"]
    lines.append("")
    if flags:
        lines.append("**Regression flags** (--fail-on-regression would exit "
                     "non-zero):")
        for flag in flags:
            lines.append(f"- {flag}")
    else:
        lines.append("No regression flags "
                     f"(recall drop, material precision drop "
                     f">{REGRESSION_MATERIAL_PP:g}pp, FP/PR increase "
                     f">{REGRESSION_FP_PER_PR:g}).")
    return "\n".join(lines)


def render_compare_text(c):
    rec = c["recall"]
    mat = c["material_precision"]
    claim = c["claim_truth_precision"]
    lines = [
        "Caduceus eval paired diff (regression fixture, not a certification)",
        f"  provenance {c['baseline']['provenance']} | "
        f"eval set {c['eval_set_version']} | baseline "
        f"{c['baseline'].get('caduceus_sha', '?')} -> candidate "
        f"{c['candidate'].get('caduceus_sha', '?')} | primary defects "
        f"{c['primary_defects']}",
        f"Primary recall:        "
        f"{fmt_prop(*rec['baseline'])} -> {fmt_prop(*rec['candidate'])} "
        f"({rec['candidate'][0] - rec['baseline'][0]:+d} defects)",
        f"Material precision:    {fmt_prop(*mat['baseline'])} -> "
        f"{fmt_prop(*mat['candidate'])} "
        + (f"({mat['delta_pp']:+.1f}pp)" if mat["delta_pp"] is not None else ""),
        f"Claim-truth precision: {fmt_prop(*claim['baseline'])} -> "
        f"{fmt_prop(*claim['candidate'])} "
        + (f"({claim['delta_pp']:+.1f}pp)" if claim["delta_pp"] is not None
           else ""),
        f"FP/PR:                 {fmt_per_pr_pair(c['fp_per_pr'])}",
        f"FP+nit/PR:             {fmt_per_pr_pair(c['fp_plus_nit_per_pr'])}",
        f"Verifier kill rate:    "
        f"{fmt_prop(*c['verifier_kill_rate']['baseline'])} -> "
        f"{fmt_prop(*c['verifier_kill_rate']['candidate'])}",
        f"Cost per scan:         "
        f"{fmt_usd(c['cost_per_scan_usd']['baseline'])} -> "
        f"{fmt_usd(c['cost_per_scan_usd']['candidate'])}"
        + (f" ({c['cost_per_scan_usd']['delta_pct']:+.1f}%)"
           if c['cost_per_scan_usd'].get('delta_pct') is not None else ""),
        f"Latency median:        "
        f"{c['latency_median_s']['baseline']} -> "
        f"{c['latency_median_s']['candidate']}",
    ]
    for key, label in (("standard", "Standard (stress=false)"),
                       ("stress", "Stress (stress=true)")):
        block = c["by_stress"][key]
        lines.append(f"  {label}: material "
                     f"{fmt_prop(*block['material_precision']['baseline'])} -> "
                     f"{fmt_prop(*block['material_precision']['candidate'])} | "
                     f"FP/PR {fmt_per_pr_pair(block['fp_per_pr'])} | "
                     f"FP+nit/PR {fmt_per_pr_pair(block['fp_plus_nit_per_pr'])} | "
                     f"recall {fmt_prop(*block['recall']['baseline'])} -> "
                     f"{fmt_prop(*block['recall']['candidate'])}")
    lines.append(f"Gained: {', '.join(c['gained_defects']) or 'none'}")
    lines.append(f"Lost:   {', '.join(c['lost_defects']) or 'none'}")
    if c["regression_flags"]:
        lines.append("REGRESSION FLAGS:")
        lines.extend(f"  - {flag}" for flag in c["regression_flags"])
    else:
        lines.append("No regression flags.")
    lines.append("Note: paired flip-counting is the only defensible "
                 "comparison at this fixture size; deltas inside the Wilson "
                 "CI overlap are noise, not signal.")
    return "\n".join(lines)


def regression_exit(c):
    return 3 if c["regression_flags"] else 0


EXAMPLE_GT = {
    "eval_set_version": "synthetic-example",
    "prs": [
        {"pr": 613, "stratum": "bug", "stress": False,
         "defects": [{"id": "613-D1", "summary": "loop breaks on tick Err",
                      "status": "historical"}]},
        {"pr": 722, "stratum": "clean", "stress": False, "defects": []},
        {"pr": 847, "stratum": "seeded", "stress": False,
         "defects": [{"id": "847-S1", "summary": "seeded band off-by-one",
                      "status": "planted"}]},
        {"pr": 900, "stratum": "seeded", "stress": False,
         "defects": [{"id": "900-S1", "summary": "proposed, not planted",
                      "status": "proposed-not-planted"}]},
    ],
}
EXAMPLE_RUN = {
    "run": {"eval_set_version": "synthetic-example", "synthetic_smoke": True,
            "caduceus_sha": "EXAMPLE",
            "finder_model": "example-finder", "verifier_model": "example-verifier",
            "prompt_hash": "EXAMPLE", "config_hash": "EXAMPLE"},
    "prs": [
        {"pr": 613, "cost_usd": 1.20, "latency_s": 300, "finder_candidates": 6,
         "verifier_killed": 3,
         "findings": [
             {"id": "a", "confidence": 82, "severity": "blocking",
              "gate_action": "persist",
              "label": "true_defect", "matched_defect_id": "613-D1"},
             {"id": "b", "confidence": 55, "severity": "warning",
              "gate_action": "persist",
              "label": "false_positive", "matched_defect_id": None}]},
        {"pr": 722, "cost_usd": 0.80, "latency_s": 240, "finder_candidates": 4,
         "verifier_killed": 3,
         "findings": [
             {"id": "c", "confidence": 61, "severity": "suggestion",
              "gate_action": "persist",
              "label": "style_or_nit", "matched_defect_id": None},
             {"id": "c2", "confidence": 90, "severity": "blocking",
              "gate_action": "drop",
              "label": "false_positive", "matched_defect_id": None}]},
        {"pr": 847, "cost_usd": 1.00, "latency_s": 360, "finder_candidates": 5,
         "verifier_killed": 4,
         "findings": [
             # no gate_action: the <40 fallback decides (48 posts, 39 drops)
             {"id": "d", "confidence": 48, "severity": "warning",
              "label": "true_defect", "matched_defect_id": "847-S1"},
             {"id": "e", "confidence": 39, "severity": "warning",
              "label": "false_positive", "matched_defect_id": None},
             # explicit persist overrides the <40 heuristic
             {"id": "f", "confidence": 30, "severity": "suggestion",
              "gate_action": "persist",
              "label": "false_positive", "matched_defect_id": None}]},
        {"pr": 900, "cost_usd": None, "latency_s": None,
         "finder_candidates": None, "verifier_killed": None, "findings": []},
    ],
}


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("--ground-truth")
    ap.add_argument("--findings")
    ap.add_argument("--baseline",
                    help="paired mode: diff --findings (candidate) against "
                         "this baseline run over the same ground truth")
    ap.add_argument("--markdown", action="store_true",
                    help="paired mode: emit Markdown (for $GITHUB_STEP_SUMMARY)")
    ap.add_argument("--fail-on-regression", action="store_true",
                    help="paired mode: exit 3 when primary recall drops, "
                         "material precision drops >5pp, or FP/PR rises >0.25")
    ap.add_argument("--json", action="store_true", help="emit JSON instead of text")
    ap.add_argument("--example", action="store_true",
                    help="run the inline synthetic example (no Caduceus, no spend)")
    args = ap.parse_args(argv)

    if args.example:
        if args.baseline:
            ap.error("--baseline is not available with --example")
        gt, run = EXAMPLE_GT, EXAMPLE_RUN
    elif args.ground_truth and args.findings and args.baseline:
        with open(args.ground_truth) as fh:
            gt = json.load(fh)
        with open(args.baseline) as fh:
            base = json.load(fh)
        with open(args.findings) as fh:
            cand = json.load(fh)
        try:
            comparison = compare(gt, base, cand)
        except SystemExit as exc:
            print(f"ERROR: {exc}", file=sys.stderr)
            return 2
        if args.json:
            print(json.dumps(comparison, indent=2, default=str))
        elif args.markdown:
            print(render_compare_markdown(comparison))
        else:
            print(render_compare_text(comparison))
        return regression_exit(comparison) if args.fail_on_regression else 0
    elif args.ground_truth and args.findings:
        with open(args.ground_truth) as fh:
            gt = json.load(fh)
        with open(args.findings) as fh:
            run = json.load(fh)
    else:
        ap.error("give --example, or --ground-truth with --findings "
                 "(and optionally --baseline)")

    errors = validate(gt, run)
    if errors:
        for e in errors:
            print(f"ERROR: {e}", file=sys.stderr)
        return 2
    result = score(gt, run)
    if args.json:
        # Only proportion pairs support Wilson intervals. Counts per PR can exceed one.
        print(json.dumps(result, indent=2, default=str))
    else:
        print(render(result))
    return 0


if __name__ == "__main__":
    sys.exit(main())
