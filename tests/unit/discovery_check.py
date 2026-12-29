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
    cases = events[1:-1]
    if (
        len(events) < 2
        or events[0].get("type") != "suite"
        or events[0].get("event") != "discovery"
        or events[-1].get("type") != "suite"
        or events[-1].get("event") != "completed"
        or any(row.get("type") != "test" or row.get("event") != "discovered" for row in cases)
        or events[-1].get("tests") != len(cases)
        or events[-1].get("ignored") != sum(row["ignore"] for row in cases)
    ):
        raise ValueError(f"{executable}: incomplete libtest discovery")
    return cases


def target_id(target):
    (kind,) = target["kind"]
    return f"{kind}/{target['name']}", Path(target["src_path"]).resolve()


def direct_tests(path, *, allow_gates=False):
    # Mask strings and line comments without moving compiler spans. Stop at syntax that
    # can enclose arbitrary examples or templates rather than guessing where it ends.
    code = re.sub(
        r'''//[^\n]*|'(?:\\.|[^'\\])'|r(#*)".*?"\1|"(?:\\.|[^"\\])*"''',
        lambda match: re.sub(r"[^\n]", " ", match[0]),
        path.read_text(),
        flags=re.DOTALL,
    )
    code = re.split(r"/\*|\bmacro_rules\s*!|!\s*\{", code, maxsplit=1)[0]
    if not allow_gates and re.search(r"#!?\s*\[\s*cfg(?:_attr)?\s*\(", code):
        return
    for match in re.finditer(
        r"(?m)^[ \t]*#\[(?:tokio::)?test(?:\([^\]\n]*\))?\]\s*"
        r"(?:#\[ignore[^\]\n]*\]\s*)?(?:async\s+)?fn\s+(\w+)\s*\(",
        code,
    ):
        prefix = code[: match.start(1)]
        if prefix.count("(") == prefix.count(")") and prefix.count("[") == prefix.count("]"):
            yield prefix.count("\n") + 1, len(prefix.rpartition("\n")[2]) + 1, match[1]


def module_links(root):
    # Inactive modules have no spans on this host. A plausible link can only soften a finding.
    for directory in ("src", "tests"):
        for path in (root / directory).rglob("*.rs"):
            code = re.sub(r"//.*", "", path.read_text())
            for name in re.findall(r"\bmod\s+(\w+)\s*;", code):
                yield path.parent / f"{name}.rs"
                yield path.with_suffix("") / f"{name}.rs"
            for link in re.findall(
                r'(?:#\[\s*(?:cfg_attr\([^]\n]*,\s*)?path\s*=|\binclude!\s*\()\s*'
                r'(?:r#*)?"([^"\n]+\.rs)"', code
            ):
                yield (path.parent / link).resolve()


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
        if not path.is_file() or (line, column, name) not in direct_tests(path, allow_gates=True):
            print(f"warning: ambiguous shared span at {label}", file=sys.stderr)
            continue
        examples = ", ".join(f"{binary} {case}" for binary, case in sorted(registrations)[:3])
        errors.append(f"{label}: registered {len(registrations)} times, including {examples}")

    missing = [p for p in (root / "tests").rglob("*_test.rs") if p.resolve() not in covered]
    links = set(module_links(root)) if missing else set()
    for path in sorted(missing):
        if path.resolve() in links or not any(direct_tests(path)):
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
    try:
        sys.exit(main())
    except (ValueError, KeyError, OSError, subprocess.CalledProcessError) as error:
        print(f"discovery input error: {error}", file=sys.stderr)
        sys.exit(2)
