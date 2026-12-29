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
        or not all(isinstance(row, dict) for row in events)
        or events[0].get("type") != "suite"
        or events[0].get("event") != "discovery"
        or events[-1].get("type") != "suite"
        or events[-1].get("event") != "completed"
        or not all(valid_case(row) for row in cases)
    ):
        raise ValueError(f"{executable}: incomplete libtest discovery")
    end = events[-1]
    counts = {"tests": len(cases), "ignored": sum(row["ignore"] for row in cases)}
    # The JSON format is unstable. Check optional counts when the harness supplies them.
    if "total" in end:
        counts["total"] = len(cases)
    if "benchmarks" in end:
        counts["benchmarks"] = 0
    if any(type(end.get(key)) is not int or end[key] != count for key, count in counts.items()):
        raise ValueError(f"{executable}: incomplete libtest discovery counts")
    return cases


def valid_case(row):
    return (
        row.get("type") == "test"
        and row.get("event") == "discovered"
        and isinstance(row.get("ignore"), bool)
        and all(isinstance(row.get(key), str) for key in ("name", "source_path"))
        and all(type(row.get(key)) is int for key in ("start_line", "start_col"))
    )


def target_id(target):
    (kind,) = target["kind"]
    return f"{kind}/{target['name']}", Path(target["src_path"]).resolve()


def verify_plain(executable, cases):
    for flags in ([], ["--ignored"]):
        command = [executable, "--list", *flags]
        lines = subprocess.check_output(command, text=True).splitlines()
        expected = [c["name"] + ": test" for c in cases if not flags or c["ignore"]]
        if (
            not lines
            or not re.fullmatch(rf"{len(expected)} tests?, 0 benchmarks?", lines[-1])
            or sorted(filter(None, lines[:-1])) != sorted(expected)
        ):
            raise ValueError(f"{' '.join(command)} disagrees with JSON discovery")


def inventory(root, listings):
    files = subprocess.check_output(["git", "ls-files", "-z", "--", "src", "tests"], text=True)
    tracked = set(files.split("\0"))

    def source(raw):
        path = (root / raw).resolve(strict=True)
        relative = path.relative_to(root).as_posix()
        if (
            relative not in tracked
            or not path.is_file()
            or not re.fullmatch(r"(?:src|tests)/(?:[\w.-]+/)*[\w.-]+\.rs", relative)
        ):
            raise ValueError("expected a tracked Rust source in the checkout")
        return relative

    result = {}
    for (binary, entry), cases in listings.items():
        if binary in result or not re.fullmatch(r"(?:lib|bin|test)/[\w-]+", binary):
            raise ValueError("invalid or repeated inventory target")
        source(entry)
        rows = []
        for case in cases:
            name, line, column = case["name"], case["start_line"], case["start_col"]
            if not re.fullmatch(r"\w+(?:::\w+)*", name) or min(line, column) < 1:
                raise ValueError("invalid inventory case")
            # Never export raw events, which can contain arbitrary text such as ignore reasons.
            rows.append((name, case["ignore"], source(case["source_path"]), line, column))
        result[binary] = sorted(rows)
    return result


def group_end(text, start, *, comment=False):
    # A mismatched or unfinished token tree has no reliable resumption point.
    pairs = {"(": ")", "[": "]", "{": "}", "/*": "*/"}
    marks = re.compile(r"/\*|\*/" if comment else r"[][(){}]")
    stack = []
    for mark in marks.finditer(text, start):
        if mark[0] in pairs:
            stack.append(pairs[mark[0]])
        elif stack.pop() != mark[0]:
            break
        elif not stack:
            return mark.end()
    return len(text)


def masked_code(text, *, keep_paths=False):
    # Keep compiler offsets and literal module paths. Block comments nest even inside examples.
    literal = re.compile(
        r'''//[^\n]*|/\*|'(?:\\.|[^'\\])'|r(#*)".*?(?:"\1|\Z)|"(?:\\.|[^"\\])*(?:"|\Z)''',
        re.DOTALL,
    )
    parts = []
    pos = 0
    while token := literal.search(text, pos):
        parts.append(text[pos : token.start()])
        pos = token.end()
        if token[0] == "/*":
            pos = group_end(text, token.start(), comment=True)
        if keep_paths and re.fullmatch(r'(?:r#*)?"[\w ./-]+\.rs"#*', token[0]):
            parts.append(token[0])
        else:
            parts.append(re.sub(r"[^\n]", " ", text[token.start() : pos]))
    return "".join(parts) + text[pos:]


def attribute_names(attrs):
    # A cfg_attr predicate can contain commas. Any payload after it may apply on another host.
    pending = list(attrs)
    names = set()
    boundary = re.compile(r"[,)(\[{]")
    while pending:
        attr = pending.pop()
        wrapper = re.match(r"cfg_attr\s*\(", attr)
        if not wrapper:
            names.add(re.split(r"[(=]", attr, 1)[0].strip())
            continue
        pos = wrapper.end()
        start = None
        while mark := boundary.search(attr, pos):
            if mark[0] in "([{":
                pos = group_end(attr, mark.start())
                continue
            if start is not None and (payload := attr[start : mark.start()].strip()):
                pending.append(payload)
            start = pos = mark.end()
    return names


def module_items(code):
    # Outer attributes end with their item. Inner attributes apply until the module closes.
    scopes = [frozenset()]
    attrs = []
    start = pos = 0
    boundary = re.compile(r"#\s*(!?)\s*\[|[;{}(\[]")
    while mark := boundary.search(code, pos):
        kind = mark[0][-1]
        pos = mark.end()
        if kind in "([":
            pos = group_end(code, pos - 1)
            if mark[1] is not None:
                attr = code[mark.end() : pos - 1].strip()
                if mark[1]:
                    scopes[-1] |= attribute_names([attr])
                else:
                    attrs.append(attr)
                start = pos
            continue
        if kind == "}":
            if len(scopes) == 1:
                return
            scopes.pop()
        else:
            head = code[start:pos]
            names = scopes[-1] | attribute_names(attrs)
            yield start, head, attrs, names
            # Only descend into inline modules. Macro inputs and function bodies are opaque.
            if kind == "{":
                if re.search(r"\bmod\s+\w+\s*\{$", head):
                    scopes.append(names)
                else:
                    pos = group_end(code, pos - 1)
        attrs = []
        start = pos


def direct_tests(path, *, allow_gates=False):
    # The optional ABI string after extern is already masked to whitespace.
    signature = re.compile(
        r"\s*(?:pub\b\s*(?:\(\s*(?:crate|self|super|in\s+(?:crate|self|super)"
        r"(?:\s*::\s*(?:r#)?\w+)*)\s*\)\s*)?)?"
        r"(?:(?:async|const|extern)\s+)?fn\s+(\w+)\s*\("
    )
    code = masked_code(path.read_text())
    for start, head, attrs, names in module_items(code):
        if "cfg" in names and not allow_gates:
            continue
        if not any(re.match(r"(?:tokio::)?test(?:\s*\(|$)", attr) for attr in attrs):
            continue
        # A listing proves a gate was open. It cannot rule out a generator copying a span.
        if names - {
            "test", "tokio::test", "ignore", "should_panic", "serial", "serial_test::serial",
            "cfg", "path", "allow", "deny", "warn", "expect", "forbid", "doc",
        }:
            continue
        match = signature.match(head)
        if match:
            offset = start + match.start(1)
            yield code.count("\n", 0, offset) + 1, offset - code.rfind("\n", 0, offset), match[1]


def module_references(code):
    include = re.compile(
        r'\s*include\s*!\s*[(\[{]\s*(?:concat!\s*\([^;]*?,\s*)?(?:r#*)?"([\w ./-]+\.rs)"'
    )
    for start, head, attrs, _ in module_items(code):
        if module := re.search(r"\bmod\s+(\w+)\s*;$", head):
            if not any(re.match(r"path\s*=", a) for a in attrs):
                yield module[1], None
            for attr in attrs:
                if path := re.match(
                    r'(?:cfg_attr\s*\(.*?,\s*)?path\s*=\s*(?:r#*)?"([\w ./-]+\.rs)"',
                    attr,
                    re.S,
                ):
                    yield None, path[1]
        elif link := include.match(code, start):
            yield None, link[1]


def module_links(root):
    # Inactive modules have no spans on this host. A plausible link can only soften a finding.
    candidates = defaultdict(list)
    for source in (root / "tests").rglob("*_test.rs"):
        candidates[source.name].append(source)
    for directory in ("src", "tests"):
        for path in (root / directory).rglob("*.rs"):
            text = path.read_text()
            if "_test" not in text:
                continue
            for name, link in module_references(masked_code(text, keep_paths=True)):
                if name:
                    yield from candidates[f"{name}.rs"]  # Inline modules can change the directory.
                    continue
                resolved = (path.parent / link).resolve()
                if resolved.is_relative_to(root) and resolved.is_file():
                    yield resolved
                else:
                    suffix = link.lstrip("./")
                    for source in candidates[Path(link).name]:
                        if source.match(suffix):
                            yield source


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

    declarations = {}
    for (path, line, column, name), registrations in owners.items():
        if len(registrations) < 2:
            continue
        if not path.is_relative_to(root):
            print(f"warning: shared span outside crate for {name}", file=sys.stderr)
            continue
        label = f"{path.relative_to(root)}:{line}:{column} {name}"
        if path not in declarations:
            spans = direct_tests(path, allow_gates=True) if path.is_file() else ()
            declarations[path] = set(spans)
        if (line, column, name) not in declarations[path]:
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
    parser.add_argument("--inventory", type=Path, help="verify plain lists and write new JSON")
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
            target = target_id(message["target"])
            cases = list_cases(message["executable"])
            if args.inventory:
                if target in listings:
                    raise ValueError("repeated inventory artifact")
                verify_plain(message["executable"], cases)
            listings[target] = cases
    errors = check(root, targets, listings, optional)
    for error in errors:
        print(f"error: {error}", file=sys.stderr)
    if args.inventory and not errors:
        data = inventory(root, listings)
        with args.inventory.open("x") as output:
            json.dump(data, output, sort_keys=True, separators=(",", ":"))
    return int(bool(errors))


if __name__ == "__main__":
    try:
        sys.exit(main())
    except (ValueError, KeyError, OSError, subprocess.CalledProcessError) as error:
        print(f"discovery input error: {error}", file=sys.stderr)
        sys.exit(2)
