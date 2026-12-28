#!/usr/bin/env python3
"""Capture-to-eval adapter and blind exporter for the Caduceus eval fixture.

Stdlib only: no network, no daemon calls, no side effects beyond the files
named on the command line. Three modes:

1. Adapt capture-only scan records (``run-*.json`` written by the engine's
   capture layer) into the findings JSON ``score_eval.py`` consumes:
     python3 run_eval.py --from-captures <capture_dir> --output run.json \
         --eval-set-version 2026-12-28-v1 [--ground-truth gt.json]
   ``--ground-truth`` restricts the output to fixture PRs (in fixture
   order). Corrupt records, unstamped captures, and missing ground-truth
   PRs are refused with a non-zero exit unless ``--allow-partial`` is
   passed; problems are always listed on stderr. ``caduceus_sha`` prefers
   ``worker_binary_sha256`` and falls back to ``engine_version``;
   ``config_hash`` reads ``config_posture_sha256`` when the capture stamps
   it and stays empty otherwise; a capture without
   ``pooled_judged_micro_usd`` yields ``cost_usd: null`` (unknown), never 0.

2. Render findings blind for labelling: strips confidence, band, severity,
   verifier, gate metadata, remediation, label/matched answers and PR
   identity, scrubs leakage phrases from text fields, and writes the
   item->PR key (plus the shuffle seed) only to ``--key-out`` (required):
     python3 run_eval.py --blind-export run.json blind.json \
         --key-out key.json [--seed 12345]
   Items are shuffled before ``item_id`` is assigned, so output order
   never leaks fixture order; the sealed key file is the only place the
   join and seed exist.

3. Delegate a paired diff to ``score_eval.py``:
     python3 run_eval.py --diff-baseline gt.json baseline.json candidate.json \
         [--markdown] [--json]

Findings produced by mode 1 carry ``label: null`` — labelling is a separate
blind step, never inferred here.
"""
import argparse
import json
import os
import random
import re
import secrets
import sys
from datetime import datetime

try:
    from . import score_eval
except ImportError:  # direct script execution
    import score_eval

# Capture rows dropped by the verifier gate, by verdict or gate reason
# (GateReason::as_str() values from src/review/gate.rs).
KILL_GATE_REASONS = {"refuted", "below_drop_band"}

# Blind-render scrubbing: severity/band/confidence mentions must not reach
# raters (Lane 4). Word-bounded so prose like "suggest" survives.
SCRUB_PATTERNS = [
    (re.compile(r"\bblocking\b", re.IGNORECASE), "[scrubbed]"),
    (re.compile(r"\bwarning\b", re.IGNORECASE), "[scrubbed]"),
    (re.compile(r"\bsuggestion\b", re.IGNORECASE), "[scrubbed]"),
    (re.compile(r"confidence\s*[:=]?\s*\d+", re.IGNORECASE), "[scrubbed]"),
    (re.compile(r"high band", re.IGNORECASE), "[scrubbed]"),
    (re.compile(r"mid band", re.IGNORECASE), "[scrubbed]"),
    (re.compile(r">=70"), "[scrubbed]"),
    (re.compile(r"40-69"), "[scrubbed]"),
    (re.compile(r"<40"), "[scrubbed]"),
]

# Blind exports also strip the scoring answers themselves: re-exporting a
# labelled file must not leak labels or defect matches.
STRIP_FINDING_KEYS = ("confidence", "band", "severity", "verifier",
                      "gate_action", "gate_reason", "source_finder",
                      "remediation", "matched_defect_id", "label")
STRIP_PR_KEYS = ("pr", "pull_request")


def warn(message):
    print(f"WARNING: {message}", file=sys.stderr)


def latency_s(started_at, finished_at):
    if not started_at or not finished_at:
        return None
    try:
        start = datetime.fromisoformat(started_at.replace("Z", "+00:00"))
        finish = datetime.fromisoformat(finished_at.replace("Z", "+00:00"))
    except ValueError:
        warn(f"unparseable capture timestamps {started_at!r}/{finished_at!r}")
        return None
    return (finish - start).total_seconds()


def row_confidence(row):
    persisted = row.get("persisted_confidence")
    if persisted is not None:
        return persisted
    return row.get("final_confidence")


def row_severity(row):
    return row.get("persisted_severity") or row.get("effective_severity")


def row_to_finding(row):
    return {
        "id": row.get("finding_id"),
        "confidence": row_confidence(row),
        "severity": row_severity(row),
        "gate_action": row.get("gate_action"),
        "title": row.get("title"),
        "body": row.get("body"),
        "path": row.get("path"),
        "line": row.get("line"),
        "evidence": row.get("evidence", []),
        "label": None,
    }


def record_to_entry(rec):
    clusters = rec.get("clusters") or []
    dropped = rec.get("dropped") or []
    finder_drops = rec.get("finder_drops") or []
    killed = sum(
        1 for row in dropped
        if (row.get("verifier") or {}).get("verdict") == "refuted"
        or row.get("gate_reason") in KILL_GATE_REASONS)
    findings = [row_to_finding(c["representative"]) for c in clusters
                if c.get("representative")]
    findings += [row_to_finding(row) for row in dropped]
    micro_usd = rec.get("pooled_judged_micro_usd")
    return {
        "pr": rec.get("pull_request"),
        "cost_usd": (micro_usd / 1_000_000) if micro_usd is not None else None,
        "latency_s": latency_s(rec.get("started_at"), rec.get("finished_at")),
        "finder_candidates": len(clusters) + len(dropped) + len(finder_drops),
        "verifier_killed": killed,
        "findings": findings,
    }


def run_identity(recs):
    # Prefer the provenance stamp over the echo: worker_binary_sha256 is
    # hashed from the binary that actually ran the review; engine_version
    # is a self-reported string on pre-stamp captures.
    for rec in recs:
        if rec.get("worker_binary_sha256"):
            return rec["worker_binary_sha256"]
    for rec in recs:
        if rec.get("engine_version"):
            return rec["engine_version"]
    return None


def identity_stamps(recs):
    for rec in recs:
        prompt = rec.get("system_template_sha256")
        config = rec.get("config_posture_sha256")
        if prompt or config:
            return prompt or "", config or ""
    return "", ""


def from_captures(capture_dir, output, eval_set_version, ground_truth_path,
                  allow_partial):
    try:
        names = sorted(
            n for n in os.listdir(capture_dir)
            if n.startswith("run-") and n.endswith(".json"))
    except OSError as exc:
        print(f"ERROR: cannot read capture dir {capture_dir!r}: {exc}",
              file=sys.stderr)
        return 2
    if not names:
        warn(f"no run-*.json records in {capture_dir!r}")
    recs, problems = [], 0
    for name in names:
        path = f"{capture_dir.rstrip('/')}/{name}"
        try:
            with open(path) as fh:
                rec = json.load(fh)
        except (OSError, json.JSONDecodeError) as exc:
            warn(f"skipping corrupt capture {name!r}: {exc}")
            problems += 1
            continue
        if not isinstance(rec, dict):
            warn(f"skipping {name!r}: not a JSON object")
            problems += 1
            continue
        recs.append(rec)

    gt_prs = None
    if ground_truth_path:
        with open(ground_truth_path) as fh:
            gt = json.load(fh)
        gt_prs = [e["pr"] for e in gt["prs"]]

    prompt_hash, config_hash = identity_stamps(recs)
    entries = []
    for rec in recs:
        pr = rec.get("pull_request")
        if not pr:
            warn("skipping capture with unstamped identity (pull_request 0)")
            problems += 1
            continue
        if gt_prs is not None and pr not in gt_prs:
            warn(f"skipping capture for PR {pr}: not in ground truth")
            continue
        entries.append(record_to_entry(rec))

    if gt_prs is not None:
        order = {pr: i for i, pr in enumerate(gt_prs)}
        entries.sort(key=lambda e: order[e["pr"]])
        missing = sorted(set(gt_prs) - {e["pr"] for e in entries})
        if missing:
            warn(f"ground-truth PRs with no capture: {missing}")
            problems += len(missing)
    else:
        entries.sort(key=lambda e: e["pr"])

    if problems and not allow_partial:
        print(f"ERROR: {problems} capture problem(s); pass --allow-partial "
              f"to emit the adapted run anyway", file=sys.stderr)
        return 3

    run = {"eval_set_version": eval_set_version,
           "caduceus_sha": run_identity(recs),
           "finder_model": None,
           "verifier_model": None,
           "prompt_hash": prompt_hash,
           "config_hash": config_hash}
    with open(output, "w") as fh:
        json.dump({"run": run, "prs": entries}, fh, indent=2)
        fh.write("\n")
    print(f"{len(entries)} captures adapted -> {output} "
          f"({problems} problem(s) recorded)", file=sys.stderr)
    return 0


def scrub_text(value):
    for pattern, replacement in SCRUB_PATTERNS:
        value = pattern.sub(replacement, value)
    return value


def scrub_finding(finding):
    out = {k: v for k, v in finding.items()
           if k not in STRIP_FINDING_KEYS}
    for key in ("title", "body"):
        if isinstance(out.get(key), str):
            out[key] = scrub_text(out[key])
    evidence = out.get("evidence")
    if isinstance(evidence, list):
        cleaned = []
        for item in evidence:
            if isinstance(item, dict):
                item = dict(item)
                if isinstance(item.get("snippet"), str):
                    item["snippet"] = scrub_text(item["snippet"])
            elif isinstance(item, str):
                item = scrub_text(item)
            cleaned.append(item)
        out["evidence"] = cleaned
    return out


def blind_export(findings_path, output, key_out, seed):
    with open(findings_path) as fh:
        data = json.load(fh)
    entries = list(data.get("prs", []))
    random.Random(seed).shuffle(entries)
    items, key = [], {}
    for position, entry in enumerate(entries, start=1):
        pr = entry.get("pr")
        finding_ids = [f.get("id") for f in entry.get("findings", [])
                       if isinstance(f, dict)]
        key[str(position)] = {"pr": pr, "finding_ids": finding_ids}
        findings = [scrub_finding(f) for f in entry.get("findings", [])
                    if isinstance(f, dict)]
        items.append({"item_id": position, "findings": findings})
    run = {k: v for k, v in (data.get("run") or {}).items()
           if k not in STRIP_PR_KEYS}
    run["blind_export"] = True
    with open(output, "w") as fh:
        json.dump({"run": run, "items": items}, fh, indent=2)
        fh.write("\n")
    with open(key_out, "w") as fh:
        json.dump({"seed": seed, "items": key}, fh, indent=2)
        fh.write("\n")
    print(f"{len(items)} blind items -> {output}; sealed key (seed {seed}) "
          f"-> {key_out}", file=sys.stderr)
    return 0


def diff_baseline(gt_path, baseline_path, candidate_path, markdown, as_json):
    argv = ["--ground-truth", gt_path,
            "--baseline", baseline_path,
            "--findings", candidate_path]
    if markdown:
        argv.append("--markdown")
    if as_json:
        argv.append("--json")
    return score_eval.main(argv)


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    mode = ap.add_mutually_exclusive_group(required=True)
    mode.add_argument("--from-captures", metavar="DIR",
                      help="adapt capture records from this directory")
    mode.add_argument("--blind-export", nargs=2, metavar=("FINDINGS", "OUT"),
                      help="render findings blind for labelling")
    mode.add_argument("--diff-baseline", nargs=3,
                      metavar=("GT", "BASELINE", "CANDIDATE"),
                      help="paired diff via score_eval.py")
    ap.add_argument("--output", help="output JSON path (--from-captures)")
    ap.add_argument("--eval-set-version",
                    help="eval set version stamped into the adapted run")
    ap.add_argument("--ground-truth",
                    help="restrict --from-captures output to fixture PRs")
    ap.add_argument("--allow-partial", action="store_true",
                    help="--from-captures: emit the run despite corrupt or "
                         "missing captures (problems are listed on stderr)")
    ap.add_argument("--key-out",
                    help="sealed item->PR key with shuffle seed "
                         "(--blind-export, required)")
    ap.add_argument("--seed", type=int,
                    help="blind-export shuffle seed (default: fresh "
                         "secrets.randbits(64), recorded in the key file)")
    ap.add_argument("--markdown", action="store_true",
                    help="Markdown output (--diff-baseline)")
    ap.add_argument("--json", action="store_true",
                    help="JSON output (--diff-baseline)")
    args = ap.parse_args(argv)

    if args.from_captures:
        if not args.output:
            ap.error("--from-captures requires --output")
        return from_captures(args.from_captures, args.output,
                             args.eval_set_version, args.ground_truth,
                             args.allow_partial)
    if args.blind_export:
        findings_path, output = args.blind_export
        if not args.key_out:
            ap.error("--blind-export requires --key-out (the sealed key is "
                     "the only place item->PR identity and the shuffle seed "
                     "are written)")
        seed = args.seed if args.seed is not None else secrets.randbits(64)
        return blind_export(findings_path, output, args.key_out, seed)
    return diff_baseline(*args.diff_baseline, args.markdown, args.json)


if __name__ == "__main__":
    sys.exit(main())
