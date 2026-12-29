"""Check a single crate's Cargo metadata against its all-targets test build."""

import argparse
from collections import defaultdict
import json
import os
from pathlib import Path
import re
import subprocess
import sys


def list_cases(executable):
    # Only libtest needs the unstable JSON format for source spans. Never pass this to Cargo.
    output = subprocess.check_output(
        [executable, "--list", "-Z", "unstable-options", "--format", "json"],
        env={**os.environ, "RUSTC_BOOTSTRAP": "1"},
        text=True,
    )
    events = [json.loads(line) for line in output.splitlines()]
    cases = [row for row in events if row["event"] == "discovered" and row["type"] == "test"]
    if (
        not events
        or events[-1]["event"] != "completed"
        or events[-1]["tests"] != len(cases)
        or events[-1]["ignored"] != sum(row["ignore"] for row in cases)
    ):
        raise ValueError(f"{executable}: incomplete libtest discovery")
    return cases


def target_id(target):
    (kind,) = target["kind"]
    return f"{kind}/{target['name']}", Path(target["src_path"]).resolve()


def uncertain_module(root, path):
    # Inactive modules have no spans on this host. Possible references and gates only
    # downgrade findings, never establish ownership or a duplicate.
    text = path.read_text()
    if not re.search(r"(?m)^\s*#\[(?:tokio::)?test\b", text):
        return True
    if re.search(r"\bcfg(?:_attr)?\s*\(|\bmacro_rules!", text):
        return True
    return any(
        path.stem in other.read_text()
        for directory in ("src", "tests")
        for other in (root / directory).rglob("*.rs")
        if other != path
    )


def check(root, targets, listings, optional=()):
    owners = defaultdict(set)
    covered = set(optional)
    errors = []
    for binary, source in targets:
        covered.add(source)
        if (binary, source) not in listings:
            errors.append(f"{source.relative_to(root)}: missing {binary} in all-targets build")

    for (binary, _), cases in listings.items():
        for case in cases:
            path = (root / case["source_path"]).resolve()
            covered.add(path)
            name = case["name"]
            # Module aliases can change the prefix. Macro expansions can share one span.
            location = (path, case["start_line"], case["start_col"], name.rsplit("::", 1)[-1])
            owners[location].add((binary, name))

    for (path, line, column, name), registrations in owners.items():
        if len(registrations) < 2:
            continue
        if not path.is_relative_to(root):
            print(f"warning: shared span outside crate for {name}", file=sys.stderr)
            continue
        label = f"{path.relative_to(root)}:{line}:{column} {name}"
        lines = path.read_text().splitlines() if path.is_file() else []
        if not 0 < line <= len(lines) or f"fn {name}(" not in lines[line - 1]:
            print(f"warning: ambiguous shared span at {label}", file=sys.stderr)
            continue
        examples = ", ".join(f"{binary} {case}" for binary, case in sorted(registrations)[:3])
        errors.append(f"{label}: registered {len(registrations)} times, including {examples}")

    for path in sorted((root / "tests").rglob("*_test.rs")):
        if path.resolve() in covered:
            continue
        if uncertain_module(root, path):
            print(f"warning: no active owner for {path.relative_to(root)}", file=sys.stderr)
        else:
            errors.append(
                f"{path.relative_to(root)}: no Cargo target or listed test owns this file. "
                "Register a [[test]] target or load it as a test module."
            )
    return errors


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("metadata", type=Path, help="cargo metadata --no-deps --format-version 1")
    parser.add_argument(
        "artifacts", type=Path, help="cargo test --all-targets --no-run --message-format json"
    )
    args = parser.parse_args()
    root = Path.cwd()
    metadata = json.loads(args.metadata.read_text())
    (package,) = metadata["packages"]
    if Path(package["manifest_path"]).resolve() != root / "Cargo.toml":
        raise ValueError("run discovery from the crate root with local Cargo metadata")
    targets, optional = set(), set()
    for target in package["targets"]:
        if target.get("required-features"):
            optional.add(Path(target["src_path"]).resolve())
        elif target["test"]:
            targets.add(target_id(target))
    messages = [json.loads(line) for line in args.artifacts.read_text().splitlines()]
    if not messages or messages[-1] != {"reason": "build-finished", "success": True}:
        raise ValueError("missing successful Cargo build")
    listings = {}
    for message in messages:
        if (
            message["reason"] == "compiler-artifact"
            and message["package_id"] == package["id"]
            and message["profile"]["test"]
            and message["executable"]
        ):
            listings[target_id(message["target"])] = list_cases(message["executable"])
    errors = check(root, targets, listings, optional)
    for error in errors:
        print(f"error: {error}", file=sys.stderr)
    return int(bool(errors))


if __name__ == "__main__":
    sys.exit(main())
