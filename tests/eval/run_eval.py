#!/usr/bin/env python3
"""Capture-to-eval adapter and blind exporter for the Caduceus eval fixture.

Stdlib only: no network, no daemon calls, no side effects beyond the files
named on the command line. Three modes:

1. Adapt capture-only scan records (``run-*.json`` written by the engine's
   capture layer) into the findings JSON ``score_eval.py`` consumes:
     python3 run_eval.py --from-captures <capture_dir> --output run.json \
         --eval-set-version 2026-12-28-v1 [--ground-truth gt.json]
   Optional --run-metadata supplies the evidence missing from captures.
   See fixture/eval-set.md for the schema and diagnostic export rules.

2. Render findings blind for labelling: strips confidence, band, severity,
   verifier, gate metadata, remediation, label/matched answers and PR
   identity, scrubs leakage phrases from text fields, and writes the
   item->PR key (plus the shuffle seed) only to ``--key-out`` (required):
     python3 run_eval.py --blind-export run.json blind.json \
         --key-out key.json [--seed 12345]
   Only the sealed key records the shuffle seed, PRs and original IDs.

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

PR_REF = re.compile(r"(?:(?<![\w./-])|(?<=\.\.))refs/pull/\d+/(?:head|merge)(?![\w/-]|\.\w)")

# A repository-qualified path can also be a source path. Require a Markdown destination
# for that form and preserve its opening delimiter in the replacement.
PR_LINK = re.compile(r"""
    (?:
        (?<![\w./-])(?:(?:https?:)?//)?
        (?: (?:www\.)?github\.com/[\w.-]+/[\w.-]+/pull
          | api\.github\.com/repos/[\w.-]+/[\w.-]+/pulls )
      | (?<![\w./-])/pull
      | (?P<markdown>\]\(\s*<?)/[\w.-]+/[\w.-]+/pull
    )/\d+\b
    (?:[/?#][^\s<>()\[\]"']*[\w/=-])?
""", re.IGNORECASE | re.VERBOSE)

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
    (re.compile(r"(?:\b(?:pr|pull request)\s*#?|#)\d+\b", re.IGNORECASE), "[scrubbed]"),
    (re.compile(r"\b(?:" + "|".join(score_eval.LABELS) + r")\b", re.IGNORECASE), "[scrubbed]"),
]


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
        "pr": rec["pull_request"],
        "run_id": rec.get("run_id"),
        "head_sha": rec.get("head_sha") or None,
        "merge_base_sha": rec.get("merge_base_sha") or None,
        "cost_usd": (micro_usd / 1_000_000) if micro_usd is not None else None,
        "latency_s": latency_s(rec.get("started_at"), rec.get("finished_at")),
        "finder_candidates": len(clusters) + len(dropped) + len(finder_drops),
        "verifier_killed": killed,
        "findings": findings,
    }


def run_identity(records, version, metadata):
    stamps = {
        "repository": "repository", "engine_version": "engine_version",
        "worker_binary_sha256": "caduceus_sha", "system_template_sha256": "system_template_sha256",
        "config_posture_sha256": "config_hash", "execution_regime": "execution_regime",
        "route_class": "route_class", "gate_signal": "gate_signal",
    }
    run = {"eval_set_version": version}
    for key, field in stamps.items():
        values = set()
        for rec in records:
            value = rec.get(key)
            if value is not None and not isinstance(value, str):
                raise ValueError(f"invalid {key} for PR {rec['pull_request']}")
            values.add(value or None)
        if len(values) > 1:
            raise ValueError(f"inconsistent {key} across retained captures")
        run[field] = next(iter(values), None)
    for key in ("finder_model", "verifier_model", "endpoint_id", "prompt_hash"):
        run[key] = metadata.get(key)
    return run


def read_captures(capture_dir, fixture):
    names = sorted(n for n in os.listdir(capture_dir)
                   if n.startswith("run-") and n.endswith(".json"))
    if not names:
        warn(f"no run-*.json records in {capture_dir!r}")
    retained, problems = {}, 0
    for name in names:
        try:
            with open(os.path.join(capture_dir, name)) as fh:
                rec = json.load(fh)
        except (OSError, ValueError) as exc:
            warn(f"skipping corrupt capture {name!r}: {exc}")
            problems += 1
            continue
        if not isinstance(rec, dict):
            warn(f"skipping {name!r}: not a JSON object")
            problems += 1
            continue
        pr = rec.get("pull_request")
        if type(pr) is not int or pr <= 0:
            warn(f"skipping {name!r}: unstamped or invalid pull_request")
            problems += 1
            continue
        if fixture is not None and pr not in fixture:
            warn(f"skipping capture for PR {pr}: not in ground truth")
            continue
        if pr in retained:
            raise ValueError(f"duplicate PR {pr} in captures")
        schema = rec.get("capture_schema_version")
        if type(schema) is not int or schema != 1:
            raise ValueError(f"PR {pr}: unsupported capture_schema_version")
        retained[pr] = rec

    return retained, problems


def check_metadata(gt, version, metadata, retained):
    if metadata is None:
        return {}
    if gt is None or metadata.get("eval_set_version") != version:
        raise ValueError("run metadata requires matching ground truth eval_set_version")
    if metadata.get("repository") != gt.get("repository", score_eval.FIXTURE_REPOSITORY):
        raise ValueError("run metadata repository mismatch")
    # A different run of the same fixture can have identical binary and config stamps.
    unknown = metadata.keys() - {"eval_set_version", "repository", "capture_ids", "patches",
                                  "finder_model", "verifier_model", "endpoint_id", "prompt_hash"}
    if unknown:
        raise ValueError(f"unexpected run metadata: {sorted(unknown)}")
    ids = metadata["capture_ids"]
    for pr, rec in retained.items():
        if not rec.get("run_id") or ids.get(str(pr)) != rec["run_id"]:
            raise ValueError(f"PR {pr}: run_id mismatch in capture_ids")
    patches = dict(metadata.get("patches", {}))
    by_pr = {}
    for entry in gt["prs"]:
        patch = score_eval.planted_patch(entry)
        if not patch or patch["id"] not in patches:
            continue
        attestation = patches.pop(patch["id"])
        pr = entry["pr"]
        errors = score_eval.patch_errors(entry, attestation)
        if errors:
            raise ValueError("; ".join(errors))
        if pr in retained and attestation["head_sha"] != retained[pr].get("head_sha"):
            raise ValueError(f"PR {pr}: patched head_sha mismatch")
        by_pr[pr] = attestation
    if patches:
        raise ValueError(f"patch metadata for unknown or unplanted defects: {sorted(patches)}")
    return by_pr


def adapt(capture_dir, output, eval_set_version, gt, allow_partial, metadata):
    fixture = {}
    if gt is not None:
        if not (eval_set_version or "").strip() or gt.get("eval_set_version") != eval_set_version:
            raise ValueError("missing or mismatched eval_set_version")
        for entry in gt["prs"]:
            pr = entry["pr"]
            if type(pr) is not int or pr <= 0:
                raise ValueError(f"invalid ground truth PR {pr!r}")
            if pr in fixture:
                raise ValueError(f"duplicate PR {pr} in ground truth")
            fixture[pr] = entry

    retained, problems = read_captures(capture_dir, fixture if gt is not None else None)
    patches = check_metadata(gt, eval_set_version, metadata, retained)
    run = run_identity(retained.values(), eval_set_version, metadata or {})
    entries = []
    for pr in fixture if gt is not None else sorted(retained):
        if pr not in retained:
            warn(f"ground-truth PR {pr} has no capture")
            problems += 1
            continue
        entry = record_to_entry(retained[pr])
        if gt is not None and (not entry["head_sha"] or not run["repository"]):
            warn(f"PR {pr}: unstamped head_sha or repository")
            problems += 1
        if pr in patches:
            entry["frozen_head_sha"] = patches[pr]["frozen_head_sha"]
            entry["patch_sha256"] = patches[pr]["patch_sha256"]
        entries.append(entry)

    complete = (gt is not None and entries and not problems
                and all(run[k] for k in score_eval.RUN_FIELDS)
                and all(not score_eval.planted_patch(row) or pr in patches
                        for pr, row in fixture.items()))
    run["provenance"] = "verified" if complete else "unverified"
    result = {"run": run, "prs": entries}
    errors = score_eval.identity_errors(gt, result)
    if errors:
        raise ValueError("; ".join(errors))
    if problems and not allow_partial:
        print(f"ERROR: {problems} capture problem(s); pass --allow-partial "
              f"to emit the adapted run anyway", file=sys.stderr)
        return 3
    with open(output, "w") as fh:
        json.dump(result, fh, indent=2)
        fh.write("\n")
    print(f"{len(entries)} captures adapted -> {output} "
          f"({problems} problem(s) recorded, provenance {run['provenance']})", file=sys.stderr)
    return 0


def from_captures(capture_dir, output, eval_set_version, ground_truth_path,
                  allow_partial, metadata_path=None):
    def load(path):
        if path is not None:
            with open(path) as fh:
                data = json.load(fh)
            if not isinstance(data, dict):
                raise ValueError(f"expected a JSON object in {path}")
            return data

    try:
        return adapt(capture_dir, output, eval_set_version, load(ground_truth_path),
                     allow_partial, load(metadata_path))
    except (OSError, ValueError, KeyError, TypeError, AttributeError) as exc:
        print(f"ERROR: {exc}", file=sys.stderr)
        return 2


def scrub_finding(finding, alias, ids):
    def scrub(text):
        text = PR_LINK.sub(r"\g<markdown>[scrubbed]", text)
        text = PR_REF.sub("[scrubbed]", text)
        if ids:
            text = ids.sub("[scrubbed]", text)
        for pattern, replacement in SCRUB_PATTERNS:
            text = pattern.sub(replacement, text)
        return text

    def fields(row, text_fields, line_fields):
        result = {key: scrub(row[key]) for key in text_fields if isinstance(row.get(key), str)}
        result.update({key: row[key] for key in line_fields if type(row.get(key)) is int})
        return result

    out = {"id": alias, **fields(finding, ("title", "body", "path"), ("line",))}
    if isinstance(finding.get("evidence"), list):
        out["evidence"] = [
            scrub(item) if isinstance(item, str)
            else fields(item, ("path", "snippet"), ("line_start", "line_end"))
            for item in finding["evidence"] if isinstance(item, (dict, str))
        ]
    return out


def blind_items(data, seed):
    entries = list(data["prs"])
    random.Random(seed).shuffle(entries)
    items, key = [], {}
    seen_prs = set()
    originals = {token for entry in entries for f in entry["findings"]
                 for token in (f["id"], f.get("matched_defect_id")) if token}
    # Cross-references can precede the referenced row. Match longer IDs before their prefixes.
    tokens = sorted(originals, key=lambda t: (-len(t), t))
    ids = (re.compile(r"(?<!\w)(?:" + "|".join(map(re.escape, tokens)) + r")(?!\w)")
           if tokens else None)
    counter = 0
    for position, entry in enumerate(entries, start=1):
        pr = entry["pr"]
        if type(pr) is not int or pr in seen_prs:
            raise ValueError("blind export requires unique PRs")
        seen_prs.add(pr)
        findings, mapping = [], {}
        for f in entry["findings"]:
            fid = f["id"]
            if not isinstance(fid, str) or not fid.strip() or fid in mapping.values():
                raise ValueError("blind export requires unique finding IDs within each PR")
            # Number only after shuffling. Even an input ID in the alias namespace must change.
            counter += 1
            while f"item-{counter}" in originals:
                counter += 1
            alias = f"item-{counter}"
            mapping[alias] = fid
            findings.append(scrub_finding(f, alias, ids))
        key[str(position)] = {"pr": pr, "finding_ids": mapping}
        items.append({"item_id": position, "findings": findings})
    run = {"blind_export": True}
    version = (data.get("run") or {}).get("eval_set_version")
    if isinstance(version, str):
        run["eval_set_version"] = version
    return {"run": run, "items": items}, {"seed": seed, "items": key}


def blind_export(findings_path, output, key_out, seed):
    try:
        if (os.path.realpath(output) == os.path.realpath(key_out)
                or os.path.lexists(output) or os.path.lexists(key_out)):
            raise ValueError("blind output and key require distinct, unused paths")
        with open(findings_path) as fh:
            blind, key = blind_items(json.load(fh), seed)
        with open(key_out, "x", opener=lambda path, flags: os.open(path, flags, 0o600)) as fh:
            json.dump(key, fh, indent=2)
            fh.write("\n")
        with open(output, "x") as fh:
            json.dump(blind, fh, indent=2)
            fh.write("\n")
    except (OSError, ValueError, KeyError, TypeError, AttributeError) as exc:
        print(f"ERROR: {exc}", file=sys.stderr)
        return 2
    print(f"{len(blind['items'])} blind items -> {output}; sealed key -> {key_out}",
          file=sys.stderr)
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
    ap.add_argument("--run-metadata",
                    help="model, endpoint, prompt and patch attestations (see fixture/eval-set.md)")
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
                             args.allow_partial, args.run_metadata)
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
