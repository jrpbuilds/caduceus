"""Run the CI scope steps against disposable base and head commits."""

import os
from pathlib import Path
import shutil
import subprocess
import tomllib

import pytest
import yaml

ROOT = Path(__file__).resolve().parents[2]
SCRIPT = "scripts/ci-rust-scope.sh"
CI = ".github/workflows/ci.yml"
WORKER = ".github/workflows/release-worker-image.yml"
REPRO = ".github/workflows/repro-attribution.yml"
OCI = "oci-live-certification"
RUST_JOBS = ("rust-stable", "clippy")
WORKFLOW = yaml.load((ROOT / CI).read_text(), Loader=yaml.BaseLoader)


def git(repo, *args):
    return subprocess.check_output(["git", *args], cwd=repo, text=True).strip()


@pytest.fixture
def repo(tmp_path, monkeypatch):
    monkeypatch.setenv("GIT_CONFIG_GLOBAL", os.devnull)
    for key in ("GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE"):
        monkeypatch.delenv(key, raising=False)
    repo = tmp_path / "repo"
    repo.mkdir()
    git(repo, "init", "-q")
    git(repo, "config", "user.name", "CI")
    git(repo, "config", "user.email", "ci@example.invalid")
    (repo / SCRIPT).parent.mkdir()
    shutil.copyfile(ROOT / SCRIPT, repo / SCRIPT)
    return repo


def commit(repo, *paths):
    for name in paths:
        path = repo / name
        path.parent.mkdir(parents=True, exist_ok=True)
        with path.open("a") as file:
            file.write(f"{name}\n")
    git(repo, "add", "-A")
    git(repo, "commit", "-qm", "test(ci): change fixture")
    return git(repo, "rev-parse", "HEAD")


def scope_step(job):
    steps = WORKFLOW["jobs"][job]["steps"]
    return next(step for step in steps if step.get("id") == "scope")


def scope(repo, job, base="", head="", event="pull_request"):
    step = scope_step(job)
    values = {
        "${{ github.event_name }}": event,
        "${{ github.event.pull_request.base.sha }}": base if event == "pull_request" else "",
        "${{ github.event.pull_request.head.sha }}": head if event == "pull_request" else "",
        "${{ github.event.before }}": base if event == "push" else "",
        "${{ github.sha }}": head if event == "push" else "",
    }
    env = {key: values[expr] for key, expr in step["env"].items()}
    output = repo.parent / "output"
    output.write_text("")
    subprocess.run(
        ["bash", "-e", "-c", step["run"]],
        cwd=repo,
        env={**os.environ, **env, "GITHUB_OUTPUT": output, "RUNNER_TEMP": repo.parent},
        check=True,
    )
    return output.read_text().strip()


@pytest.mark.parametrize(
    "path,rust,cert",
    [
        (WORKER, True, False),
        (REPRO, True, False),
        (CI, True, True),
        (".github/workflows/oci-certify.yml", False, True),
        (".github/workflows/oci-live-nightly.yml", False, True),
        (".github/workflows/release.yml", False, True),
        (".github/workflows/new.yml", True, False),
        ("tests/unit/discovery_check.py", True, False),
        ("tests/unit/discovery_check_test.py", False, False),
        ("tests/unit/only.py", False, False),
        ("docs/testing.md", True, False),
        ("docs/certification/oci-certification.md", True, True),
        ("packaging/config.yaml", True, False),
        ("packaging/file with\na newline", False, False),
    ],
)
def test_pull_request_paths(repo, path, rust, cert):
    base = commit(repo, path)
    head = commit(repo, path)
    for job in RUST_JOBS:
        assert scope(repo, job, base, head) == f"rust_needed={str(rust).lower()}"
    assert scope(repo, OCI, base, head) == f"cert_needed={str(cert).lower()}"


def test_mixed_changes(repo):
    base = commit(repo)
    head = commit(repo, "packaging/control", "src/executor/run.rs", "tests/only.py")
    assert scope(repo, "rust-stable", base, head) == "rust_needed=true"
    assert scope(repo, OCI, base, head) == "cert_needed=true"


@pytest.mark.parametrize("job", ["rust-stable", OCI])
@pytest.mark.parametrize("operation", ["delete", "rename"])
def test_removing_a_watched_path(repo, job, operation):
    base = commit(repo, "src/executor/run.rs")
    source = repo / "src/executor/run.rs"
    if operation == "delete":
        source.unlink()
    else:
        (repo / "tests").mkdir()
        source.rename(repo / "tests/new.py")
    head = commit(repo)
    expected = "cert_needed=true" if job == OCI else "rust_needed=true"
    assert scope(repo, job, base, head) == expected


def test_only_pull_requests_exclude_changes_on_the_base_branch(repo):
    common = commit(repo)
    base = commit(repo, CI)
    git(repo, "checkout", "-q", common)
    head = commit(repo, "tests/only.py")
    assert scope(repo, "rust-stable", base, head) == "rust_needed=false"
    assert scope(repo, OCI, base, head) == "cert_needed=false"
    assert scope(repo, OCI, base, head, "push") == "cert_needed=true"
    assert scope(repo, OCI, common, head, "push") == "cert_needed=false"


@pytest.mark.parametrize("job", RUST_JOBS)
def test_pull_request_cannot_supply_the_scope_script(repo, job):
    base = commit(repo)
    (repo / SCRIPT).write_text('echo "rust_needed=false" >> "$GITHUB_OUTPUT"\n')
    head = commit(repo)
    assert scope(repo, job, base, head) == "rust_needed=true"


@pytest.mark.parametrize("job", RUST_JOBS)
def test_missing_base_script_runs_rust(repo, job):
    (repo / SCRIPT).unlink()
    base = commit(repo, "tests/only.py")
    head = commit(repo, "tests/only.py")
    assert scope(repo, job, base, head) == "rust_needed=true"


@pytest.mark.parametrize("job", [*RUST_JOBS, OCI])
def test_missing_head_runs_the_suite(repo, job):
    base = commit(repo)
    expected = "cert_needed=true" if job == OCI else "rust_needed=true"
    assert scope(repo, job, base, "0" * 40) == expected


@pytest.mark.parametrize("job", [*RUST_JOBS, OCI])
def test_partial_diff_runs_the_suite(repo, monkeypatch, job):
    base = commit(repo)
    head = commit(repo, "tests/only.py")
    shim = repo.parent / "git"
    shim.write_text(
        "#!/bin/sh\n"
        'if [ "$1" = diff ]; then\n'
        '  touch "$RUNNER_TEMP/diff-called"\n'
        "  printf 'tests/only.py\\0'\n"
        "  exit 42\n"
        "fi\n"
        'exec "$REAL_GIT" "$@"\n'
    )
    shim.chmod(0o755)
    monkeypatch.setenv("REAL_GIT", shutil.which("git"))
    monkeypatch.setenv("PATH", f"{repo.parent}:{os.environ['PATH']}")
    expected = "cert_needed=true" if job == OCI else "rust_needed=true"
    assert scope(repo, job, base, head) == expected
    assert (repo.parent / "diff-called").exists()


def test_push_with_missing_history_certifies(repo):
    head = commit(repo)
    assert scope(repo, OCI, "0" * 40, head, "push") == "cert_needed=true"


def normalized_guard(config):
    return " ".join(config["if"].split())


def test_attribution_reports_outside_read_only_checkout():
    def argument(command, flag):
        words = command.split()
        assert words.count(flag) == 1
        return words[words.index(flag) + 1]

    jobs = yaml.load((ROOT / REPRO).read_text(), Loader=yaml.BaseLoader)["jobs"]
    for job in ("test-head", "test-base"):
        scripts = [step.get("run", "") for step in jobs[job]["steps"]]
        (runner,) = (script for script in scripts if "cargo nextest run" in script)
        lines = [line.strip() for line in runner.replace("\\\n", "").splitlines()]
        (nextest,) = (line for line in lines if "cargo nextest run " in line)
        (reader,) = (line for line in lines if "/junit-extract.py " in line)
        assert argument(nextest, "--profile") == "ci"
        path = argument(nextest, "--config-file")
        marker = f"> {path}\n"
        (setup,) = (script for script in scripts if marker in script)
        config = tomllib.loads(setup.split(marker, 1)[1].split("\nEOF", 1)[0])
        store = Path(config["store"]["dir"])
        assert store == Path("/home/ci/target/nextest")
        assert config["profile"]["ci"]["junit"]["path"] == "junit.xml"
        report = str(store / "ci" / "junit.xml")
        if job == "test-head":
            assert argument(reader, "--junit") == report
        else:
            selected = lines.index("if [ -s /run/repro-attribution/subset-filterset.txt ]; then")
            empty = lines.index("else", selected)
            end = lines.index("fi", empty)
            actual, missing = (i for i, line in enumerate(lines) if line.startswith("junit_path="))
            assert selected < lines.index(nextest) < actual < empty
            assert empty < missing < end < lines.index(reader)
            assert lines[actual] == f'junit_path="{report}"'
            assert lines[missing] == 'junit_path="/run/repro-attribution/no-junit.xml"'
            assert argument(reader, "--junit") == '"$junit_path"'


def test_scheduled_and_ready_for_review_runs(repo):
    assert WORKFLOW["on"]["schedule"]
    assert "ready_for_review" in WORKFLOW["on"]["pull_request"]["types"]
    for job in (*RUST_JOBS, OCI):
        config = WORKFLOW["jobs"][job]
        assert config["name"] == job
        assert normalized_guard(config) == (
            "github.event_name != 'pull_request' || github.event.pull_request.draft == false "
            "|| github.event.action == 'ready_for_review'"
        )
        output = "cert_needed" if job == OCI else "rust_needed"
        command = "cargo clippy" if job == "clippy" else "cargo nextest run"
        runner = next(step for step in config["steps"] if command in step.get("run", ""))
        assert normalized_guard(runner) == f"steps.scope.outputs.{output} != 'false'"
    for job in RUST_JOBS:
        assert normalized_guard(scope_step(job)) == "github.event_name == 'pull_request'"
    assert "if" not in scope_step(OCI)
    assert scope(repo, OCI, event="schedule") == "cert_needed=true"
