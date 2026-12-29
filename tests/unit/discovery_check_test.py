import json
from pathlib import Path

import pytest

from tests.unit import discovery_check as discovery


def source(root, path, text="#[test]\nfn works() {}"):
    file = root / path
    file.parent.mkdir(parents=True, exist_ok=True)
    file.write_text(text)
    return file


def case(path, name="works", *, line=2, ignored=False):
    return {
        "type": "test",
        "event": "discovered",
        "name": name,
        "source_path": str(path),
        "start_line": line,
        "start_col": 4,
        "ignore": ignored,
    }


def test_unregistered_nested_file_and_missing_compiled_target(tmp_path):
    source(tmp_path, "tests/net/lost_test.rs")
    target = ("test/renamed", source(tmp_path, "tests/net/client_test.rs"))
    errors = discovery.check(tmp_path, [target], {})
    assert len(errors) == 2
    assert "tests/net/client_test.rs: missing test/renamed" in errors[0]
    assert "tests/net/lost_test.rs" in errors[1] and "[[test]]" in errors[1]


def test_shared_fixture_across_aliases_including_ignored(tmp_path):
    a = ("test/first", source(tmp_path, "tests/first.rs"))
    b = ("test/second", source(tmp_path, "tests/net/second_test.rs"))
    shared = source(tmp_path, "tests/fixtures/shared.rs")
    listings = {
        a: [case(shared, "fixtures::works", ignored=True)],
        b: [case("tests/net/../fixtures/shared.rs", "alias::works", ignored=True)],
    }
    (error,) = discovery.check(tmp_path, [a, b], listings)
    assert "tests/fixtures/shared.rs:2" in error
    assert "test/first fixtures::works" in error and "test/second alias::works" in error


def test_equal_names_on_distinct_paths_and_generated_cases(tmp_path, capsys):
    a = ("test/a", source(tmp_path, "tests/a_test.rs"))
    b = ("test/b", source(tmp_path, "tests/net/b_test.rs"))
    generated = source(tmp_path, "tests/fixtures/matrix.rs", "\nmatrix!(one, two);")
    listings = {
        a: [case(a[1]), case(generated, "one"), case(generated, "two")],
        b: [case(b[1]), case(generated, "one")],
    }
    assert discovery.check(tmp_path, [a, b], listings) == []
    assert "ambiguous shared span at tests/fixtures/matrix.rs" in capsys.readouterr().err


@pytest.mark.parametrize("macos", [False, True])
def test_path_loaded_module_platform_gates_and_empty_helper(tmp_path, macos, capsys):
    entry = '#[path = "../tests/net/unit_test.rs"] mod net;'
    lib = ("lib/app", source(tmp_path, "src/lib.rs", entry))
    helper = ("bin/app", source(tmp_path, "src/main.rs", "fn main() {}"))
    module = source(tmp_path, "tests/net/unit_test.rs")
    gated = source(
        tmp_path, "tests/net/apple_test.rs", '#[cfg(target_os = "macos")]\n#[test]\nfn works() {}'
    )
    cases = [case(module, "net::works")]
    if macos:
        cases.append(case(gated, "apple::works", line=3))
    assert discovery.check(tmp_path, [lib, helper], {lib: cases, helper: []}) == []
    warnings = capsys.readouterr().err
    assert "unit_test.rs" not in warnings
    assert ("apple_test.rs" in warnings) == (not macos)


def test_inactive_parent_and_macro_only_file_are_advisory(tmp_path, capsys):
    entry = '#[cfg(target_os = "macos")]\n#[path = "../tests/net/gated_test.rs"] mod gated;'
    source(tmp_path, "src/lib.rs", entry)
    source(tmp_path, "tests/net/gated_test.rs")
    source(tmp_path, "tests/net/generated_test.rs", "cases!(one, two);")
    assert discovery.check(tmp_path, [], {}) == []
    warnings = capsys.readouterr().err
    assert "gated_test.rs" in warnings and "generated_test.rs" in warnings


def test_cli_lists_only_local_harnesses_and_keeps_ignored(tmp_path, monkeypatch, capsys):
    monkeypatch.chdir(tmp_path)
    path = source(tmp_path, "tests/net/client_test.rs", "mod ignored_test;")
    ignored = source(tmp_path, "tests/net/ignored_test.rs", "#[test] #[ignore]\nfn works() {}")
    target = {"kind": ["test"], "name": "client", "src_path": str(path), "test": True}
    feature = source(tmp_path, "tests/net/optional_test.rs")
    optional = {**target, "name": "opt", "src_path": str(feature), "required-features": ["opt"]}
    package = {
        "id": "crate",
        "manifest_path": str(tmp_path / "Cargo.toml"),
        "targets": [target, optional],
    }
    Path("metadata").write_text(json.dumps({"packages": [package]}))
    harness = {
        "reason": "compiler-artifact",
        "package_id": "crate",
        "profile": {"test": True},
        "target": target,
        "executable": "harness",
    }
    messages = [
        dict(harness, package_id="dependency"),
        dict(harness, profile={"test": False}),
        harness,
        {"reason": "build-finished", "success": True},
    ]
    Path("artifacts").write_text("\n".join(map(json.dumps, messages)))
    monkeypatch.setattr("sys.argv", ["discovery", "metadata", "artifacts"])
    calls = []

    def listing(command, *, env, text):
        calls.append(command)
        assert env["RUSTC_BOOTSTRAP"] == "1"
        rows = [
            {"type": "suite", "event": "discovery"},
            case(ignored, "ignored_test::works", ignored=True),
            {"type": "suite", "event": "completed", "tests": 1, "ignored": 1},
        ]
        return "\n".join(map(json.dumps, rows))

    monkeypatch.setattr(discovery.subprocess, "check_output", listing)
    assert discovery.main() == 0
    assert not capsys.readouterr().err
    assert calls == [["harness", "--list", "-Z", "unstable-options", "--format", "json"]]
    Path("artifacts").write_text(json.dumps(messages[-1]))
    assert discovery.main() == 1


def test_truncated_listing_is_not_an_empty_helper(monkeypatch):
    monkeypatch.setattr(discovery.subprocess, "check_output", lambda *a, **kw: "")
    with pytest.raises(ValueError, match="incomplete libtest discovery"):
        discovery.list_cases("helper")
