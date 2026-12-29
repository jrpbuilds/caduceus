import json
from pathlib import Path

import pytest

from tests.unit import discovery_check as discovery


def source(root, path, text="#[test]\nfn works() {}"):
    file = root / path
    file.parent.mkdir(parents=True, exist_ok=True)
    file.write_text(text)
    return file


def case(path, name="works", *, line=2, column=4, ignored=False):
    return {
        "type": "test",
        "event": "discovered",
        "name": name,
        "source_path": str(path),
        "start_line": line,
        "start_col": column,
        "ignore": ignored,
    }


@pytest.mark.parametrize(
    "before",
    [
        "fn cfg() { #[cfg(unix)] {} }\n#[tokio::test]\nasync ",
        "#[cfg_attr(not(unix), allow(unused_imports))]\nuse std::fs;\n#[test]\n",
        '#[test]\n#[cfg_attr(not(env = "LIVE"), ignore)]\n',
        '#[test]\n#[cfg_attr(\n    not(env = "LIVE"),\n    ignore = "live only"\n)]\n',
        "#[cfg(unix)] use std::fs;\n#[test]\n",
        "#[cfg(unix)] fn helper() {}\n#[test]\n",
        "#[cfg(unix)] mod gated { #[test] fn hidden() {} }\n#[test]\n",
        "mod gated { #![cfg(unix)] #[test] fn hidden() {} }\n#[test]\n",
        "#[test]\n#[cfg_attr(any(unix, windows), allow(dead_code, unused))]\n",
        "#[test]\n#[cfg_attr(any(unix, windows), ignore, )]\n",
        '#[cfg_attr(all(unix, not(test)), ignore = "live.rs", allow(unused))]\n#[test]\n',
        "macro_rules! helper { () => {} }\n#[test]\n",
        "helper! { [({ #[test] fn hidden() {} })] }\n#[test]\n",
        "/* outer /* inner */ #[test] fn hidden() {} */\n#[test]\n",
        "/* /* λ */ */ #[test] ",
        pytest.param("#[test]\npub ", id="pub"),
        pytest.param("#[test]\npub(crate)", id="pub-crate"),
        pytest.param("#[test]\npub(self) ", id="pub-self"),
        pytest.param("#[tokio::test]\npub(crate) async ", id="pub-async"),
        pytest.param("#[test]\npub const ", id="pub-const"),
        pytest.param("#[test]\nextern ", id="extern"),
        pytest.param('#[test]\npub extern "C" ', id="pub-extern-abi"),
    ],
)
def test_direct_test_after_other_items(tmp_path, before):
    path = source(tmp_path, "lost_test.rs", before + "fn works() {}\n#[cfg(unix)] fn later() {}")
    line = before.count("\n") + 1
    column = len(before.rpartition("\n")[2]) + 4
    assert list(discovery.direct_tests(path)) == [(line, column, "works")]


@pytest.mark.parametrize(
    "declaration, line, column",
    [
        pytest.param("pub(super) fn works() {}", 3, 15, id="pub-super"),
        pytest.param("pub(in\n    crate :: outer /* λ */) fn works() {}", 4, 32, id="pub-in"),
    ],
)
def test_direct_test_with_module_visibility(tmp_path, declaration, line, column):
    path = source(tmp_path, "nested.rs", f"mod outer {{\n#[test]\n{declaration}\n}}")
    assert list(discovery.direct_tests(path)) == [(line, column, "works")]


def test_unregistered_nested_file_and_missing_compiled_target(tmp_path, capsys):
    link = '#[path = "../tests/net/lost_test.rs"] mod lost;'
    entry = f'//! lost_test.rs\n/* {link} */\nconst SAMPLE: &str = r#"{link}"#;'
    source(tmp_path, "src/lib.rs", entry + '\n#[path = "../tests/other/lost_test.rs"] mod other;')
    source(tmp_path, "tests/other/lost_test.rs")
    direct = """#[cfg(unix)] fn helper() {}
macro_rules! example { () => {} }
/* outer /* inner */ */
#[test]
#[cfg_attr(any(unix, windows), ignore)]
pub fn works() {}"""
    lost = source(tmp_path, "tests/net/lost_test.rs", direct)
    target = ("test/renamed", source(tmp_path, "tests/net/client_test.rs"))
    errors = discovery.check(tmp_path, [target], {})
    assert len(errors) == 2
    assert "tests/net/client_test.rs: missing test/renamed" in errors[0]
    assert "tests/net/lost_test.rs" in errors[1] and "[[test]]" in errors[1]
    assert discovery.check(
        tmp_path, [target], {target: [case(lost, line=6, column=8, ignored=True)]}
    ) == []
    (duplicate,) = discovery.check(tmp_path, [target], {target: aliases(lost, line=6, column=8)})
    assert "tests/net/lost_test.rs:6:8 works: registered 2 times" in duplicate
    assert "tests/net/lost_test.rs" not in capsys.readouterr().err


@pytest.mark.parametrize(
    "prefix, extra",
    [
        ("/* license */", ""),
        ("macro_rules! helper { () => {} }", "#[serial_test::serial]"),
        ("""helper! { [("}", r#")"#, ']')] }""", "#[serial]"),
        ("/* license /* nested */ } */", "#[should_panic]"),
        ("#[cfg(unix)]", ""),
    ],
)
def test_shared_fixture_across_aliases_including_ignored(tmp_path, prefix, extra):
    a = ("test/first", source(tmp_path, "tests/first.rs"))
    b = ("test/second", source(tmp_path, "tests/net/second_test.rs"))
    text = f"{prefix}\n#[test]\n{extra}\n#[ignore]\nfn works() {{}}"
    shared = source(tmp_path, "tests/fixtures/shared.rs", text)
    listings = {
        a: [case(shared, "fixtures::works", line=5, ignored=True)],
        b: [case("tests/net/../fixtures/shared.rs", "alias::works", line=5, ignored=True)],
    }
    (error,) = discovery.check(tmp_path, [a, b], listings)
    assert "tests/fixtures/shared.rs:5:4" in error
    assert "test/first fixtures::works" in error and "test/second alias::works" in error


def aliases(path, line, column=4):
    return [case(path, f"{name}::works", line=line, column=column) for name in ("red", "blue")]


def test_equal_names_on_distinct_paths_and_mismatched_column(tmp_path, capsys):
    a = ("test/a", source(tmp_path, "tests/a_test.rs"))
    b = ("test/b", source(tmp_path, "tests/net/b_test.rs"))
    listings = {a: [case(a[1])], b: [case(b[1])]}
    assert discovery.check(tmp_path, [a, b], listings) == []
    assert not capsys.readouterr().err
    listings[a].extend(aliases(a[1], line=2, column=1))
    assert discovery.check(tmp_path, [a, b], listings) == []
    assert "ambiguous shared span" in capsys.readouterr().err


@pytest.mark.parametrize(
    "template, line, col",
    [
        ("\nmatrix!(one, two);", 2, 4),
        ("macro_rules! m { () => {\n#[test]\nfn works() {}\n}; }", 3, 4),
        ("variants!(red, blue, fn works() {});", 1, 1),
        ("/* outer /* inner */\n#[test]\nfn works() {}\n*/", 3, 4),
        ("variants! { ( [ { } ] )\n#[test]\nfn works() {}\n}", 3, 4),
        ("variants![ {\n#[test]\nfn works() {}\n} ];", 3, 4),
        ("generate!({\n#[test]\nfn works() {}\n});", 3, 4),
        ("#[test]\n#[generate_cases]\nfn works() {}", 3, 4),
        ("#[generate_cases]\n#[test]\nfn works() {}", 3, 4),
        ("#[cfg_attr(unix, generate_cases)]\n#[test]\nfn works() {}", 3, 4),
        ("#[generate_cases] mod matrix {\n#[test]\nfn works() {}\n}", 3, 4),
    ],
)
def test_generated_cases_are_advisory(tmp_path, capsys, template, line, col):
    path = source(tmp_path, "tests/net/matrix_test.rs", template)
    assert discovery.check(tmp_path, [], {}) == []
    assert "no active owner" in capsys.readouterr().err
    target = ("test/matrix", path)
    other = ("test/other", source(tmp_path, "tests/other.rs"))
    red, blue = aliases(path, line, col)
    listings = {target: [red, blue], other: [red]}
    assert discovery.check(tmp_path, [target, other], listings) == []
    assert "ambiguous shared span at tests/net/matrix_test.rs" in capsys.readouterr().err


@pytest.mark.parametrize("macos", [False, True])
@pytest.mark.parametrize("space", [" ", "\n    "])
def test_path_loaded_module_platform_gates_and_empty_helper(tmp_path, macos, space, capsys):
    entry = '#[path = "../tests/net/unit_test.rs"] mod net;'
    for os in ("linux", "macos"):
        path = f"tests/{os}/platform_test.rs"
        source(tmp_path, path)
        entry += f'\n#[cfg_attr({space}target_os = "{os}",{space}path = "../{path}")]'
    lib = ("lib/app", source(tmp_path, "src/lib.rs", entry + "\nmod platform;"))
    helper = ("bin/app", source(tmp_path, "src/main.rs", "fn main() {}"))
    module = source(tmp_path, "tests/net/unit_test.rs")
    gated = source(
        tmp_path, "tests/net/apple_test.rs", '#[cfg(target_os = "macos")]\n#[test]\nfn works() {}'
    )
    active, inactive = ("macos", "linux") if macos else ("linux", "macos")
    cases = [
        case(module, "net::works"),
        case(f"tests/{active}/platform_test.rs", "platform::works"),
    ]
    if macos:
        cases.append(case(gated, "apple::works", line=3))
    assert discovery.check(tmp_path, [lib, helper], {lib: cases, helper: []}) == []
    warnings = capsys.readouterr().err
    assert "unit_test.rs" not in warnings
    assert f"tests/{inactive}/platform_test.rs" in warnings
    assert f"tests/{active}/platform_test.rs" not in warnings
    assert ("apple_test.rs" in warnings) == (not macos)


@pytest.mark.parametrize(
    "entry",
    [
        '#[path = "net/gated_test.rs"] mod gated;',
        'include!("net/gated_test.rs");',
        'include! { r#"net/gated_test.rs"# }',
        "mod net { mod gated_test; }",
        'include!(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/net/gated_test.rs"));',
    ],
)
def test_platform_module_can_be_inactive_or_listed(tmp_path, capsys, entry):
    entry = '#[cfg(target_os = "macos")]\n' + entry
    target = ("test/suite", source(tmp_path, "tests/suite.rs", entry))
    module = source(tmp_path, "tests/net/gated_test.rs")
    assert discovery.check(tmp_path, [target], {target: []}) == []
    assert "gated_test.rs" in capsys.readouterr().err
    assert discovery.check(tmp_path, [target], {target: [case(module)]}) == []
    assert not capsys.readouterr().err


def test_examples_cannot_supply_module_links(tmp_path):
    link = '#[path = "net/lost_test.rs"] mod lost;'
    text = f"""/* outer /* inner */ {link} */
macro_rules! demo {{ () => {{ {link} }}; ($item:item) => {{}} }}
demo! {{ mod lost_test; }}
#[path = "other.rs"] mod lost_test;"""
    source(tmp_path, "tests/other.rs", "")
    source(tmp_path, "tests/suite.rs", text)
    source(tmp_path, "tests/net/lost_test.rs")
    (error,) = discovery.check(tmp_path, [], {})
    assert "tests/net/lost_test.rs" in error


def test_uncertain_sources_are_advisory(tmp_path, capsys):
    source(tmp_path, "tests/net/generated_test.rs", "cases!(one, two);")
    source(tmp_path, "tests/net/comment_test.rs", "/*\n#[test]\nfn example() {}\n*/")
    source(tmp_path, "tests/net/raw_test.rs", 'const S: &str = r#"\n#[test]\nfn example() {}\n"#;')
    assert discovery.check(tmp_path, [], {}) == []
    warnings = capsys.readouterr().err
    assert warnings.count("no active owner") == 3


@pytest.mark.parametrize(
    "template",
    [
        "#![cfg(unix)]\nfn helper() {}\nTEST",
        "#[cfg(unix)] pub(crate) mod inner { fn helper() {}\nTEST\n}",
        "mod outer { #![cfg(unix)] mod inner {\nTEST\n} }",
        "#[cfg_attr(any(unix, windows), allow(unused), cfg(debug_assertions))]\nTEST",
    ],
)
def test_gated_cases_are_advisory_only_when_unlisted(tmp_path, capsys, template):
    text = template.replace("TEST", "#[test]\nfn works() {}")
    path = source(tmp_path, "tests/net/uncertain_test.rs", text)
    assert not list(discovery.direct_tests(path))
    assert discovery.check(tmp_path, [], {}) == []
    assert "no active owner" in capsys.readouterr().err
    target = ("test/suite", path)
    listed = aliases(path, text.splitlines().index("fn works() {}") + 1)
    (error,) = discovery.check(tmp_path, [target], {target: listed})
    assert "registered 2 times" in error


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
    argv = ["discovery", "metadata", "artifacts"]
    monkeypatch.setattr("sys.argv", argv)
    calls = []

    def listing(command, *, text, env=None):
        calls.append(command)
        if command[0] == "git":
            return "tests/net/client_test.rs\0tests/net/ignored_test.rs\0"
        if command in (["harness", "--list"], ["harness", "--list", "--ignored"]):
            assert env is None
            return "ignored_test::works: test\n\n1 test, 0 benchmarks\n"
        assert env["RUSTC_BOOTSTRAP"] == "1"
        rows = [
            {"type": "suite", "event": "discovery"},
            dict(case(ignored, "ignored_test::works", ignored=True), ignore_message="private"),
            {"type": "suite", "event": "completed", "tests": 1, "ignored": 1},
        ]
        return "\n".join(map(json.dumps, rows))

    monkeypatch.setattr(discovery.subprocess, "check_output", listing)
    assert discovery.main() == 0
    assert not capsys.readouterr().err
    assert calls == [["harness", "--list", "-Z", "unstable-options", "--format", "json"]]

    output = tmp_path / "inventory.json"
    monkeypatch.setattr("sys.argv", [*argv, "--inventory", str(output)])
    calls.clear()
    assert discovery.main() == 0
    assert [cmd[1:] for cmd in calls if cmd[0] == "harness"] == [
        ["--list", "-Z", "unstable-options", "--format", "json"],
        ["--list"],
        ["--list", "--ignored"],
    ]
    assert json.loads(output.read_text()) == {
        "test/client": [["ignored_test::works", True, "tests/net/ignored_test.rs", 2, 4]]
    }
    with pytest.raises(FileExistsError):
        discovery.main()
    output.unlink()
    Path("artifacts").write_text(json.dumps(messages[-1]))
    assert discovery.main() == 1
    assert not output.exists()
    monkeypatch.setattr("sys.argv", argv)
    assert discovery.main() == 1


@pytest.mark.parametrize(
    "all_tests, ignored",
    [
        ("a: test\nb: test\n2 tests, 0 benchmarks", "a: test\n1 test, 0 benchmarks"),
        ("a: test\na: test\n1 test, 0 benchmarks", "a: test\n1 test, 0 benchmarks"),
        ("a: test\na: test\n2 tests, 0 benchmarks", "0 tests, 0 benchmarks"),
        ("a: test\na: test\n2 tests, 0 benchmarks", "a: test"),
        ("a: test\n2 tests, 0 benchmarks", "a: test\n1 test, 0 benchmarks"),
    ],
)
def test_plain_inventory_checks_names_and_counts(monkeypatch, all_tests, ignored):
    def listing(command, *, text):
        return ignored if "--ignored" in command else all_tests

    monkeypatch.setattr(discovery.subprocess, "check_output", listing)
    with pytest.raises(ValueError, match="disagrees"):
        discovery.verify_plain("helper", [case("x", "a"), case("x", "a", ignored=True)])


def test_inventory_only_exports_tracked_rust_locations(tmp_path, monkeypatch):
    root = tmp_path / "crate"
    entry = source(root, "tests/main.rs")
    outside = source(tmp_path, "outside.rs")
    escape = root / "tests/link.rs"
    escape.symlink_to(outside)
    untracked = source(root, "tests/other.rs")
    files = "tests/main.rs\0tests/link.rs\0"
    monkeypatch.setattr(discovery.subprocess, "check_output", lambda *a, **kw: files)
    row = case("tests/../tests/main.rs")
    target = ("test/main", entry)
    expected = ("works", False, "tests/main.rs", 2, 4)
    assert discovery.inventory(root, {target: [row, row], ("bin/helper", entry): []}) == {
        "test/main": [expected, expected],
        "bin/helper": [],
    }
    for path in (escape, outside, "../outside.rs", untracked, "tests/missing.rs"):
        with pytest.raises((ValueError, FileNotFoundError)):
            discovery.inventory(root, {target: [case(path)]})
    for invalid in (dict(row, name="a\nb"), dict(row, start_line=0), dict(row, start_col=-1)):
        with pytest.raises(ValueError, match="case"):
            discovery.inventory(root, {target: [invalid]})
    with pytest.raises(ValueError, match="target"):
        discovery.inventory(root, {("test/../bad", entry): []})


@pytest.mark.parametrize("cases", [[], [case("tests/client.rs", ignored=True)]])
def test_discovery_requires_suite_bookends_and_counts(monkeypatch, cases):
    start = {"type": "suite", "event": "discovery"}
    end = {"type": "suite", "event": "completed", "tests": len(cases), "ignored": len(cases)}

    def read(*rows):
        output = "\n".join(map(json.dumps, rows))
        monkeypatch.setattr(discovery.subprocess, "check_output", lambda *a, **kw: output)
        return discovery.list_cases("helper")

    assert read(start, *cases, end) == cases
    assert read(start, *cases, dict(end, total=len(cases), benchmarks=0)) == cases
    for rows in (
        [],
        [*cases, end],
        [start, *cases],
        [dict(start, type="test"), *cases, end],
        [start, *cases, dict(end, type="test")],
        [start, *cases, dict(end, ignored=2)],
        [start, *cases, dict(end, tests=len(cases) + 1)],
        [start, *cases, dict(end, total=len(cases) + 1)],
        [start, *cases, dict(end, benchmarks=1)],
        [start, None, end],
        [start, dict(case("example.rs"), start_line="bad"), dict(end, tests=1, ignored=0)],
    ):
        with pytest.raises(ValueError, match="incomplete libtest discovery"):
            read(*rows)
