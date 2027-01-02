//! Fixture and contract tests for `.github/workflows/repro-attribution.yml`.
//!
//! Executable blocks (merge-base resolution, signature normalization, JUnit extraction,
//! binary-scoped subset selection, and 5-class attribution comparison)
//! are extracted directly from the workflow file at test time so the
//! bytes exercised here are the bytes that ship.

use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::process::Command;

const WORKFLOW_REL: &str = ".github/workflows/repro-attribution.yml";
const BLOCK_START: &str = ">>> signature-normalization";
const BLOCK_END: &str = "<<< signature-normalization";
const PINNED_CONTAINER: &str =
    "docker.io/library/rust:1.97-bookworm@sha256:0e2bcaef56d041a486784e54104a81aebe0da44bd03019bd70bc0401e42e4a97";

fn workflow_text() -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(WORKFLOW_REL);
    fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
}

fn extract_block(workflow: &str, start_marker: &str, end_marker: &str) -> String {
    let mut lines = workflow.lines();
    lines
        .by_ref()
        .position(|l| l.contains(start_marker))
        .unwrap_or_else(|| panic!("start marker `{start_marker}` missing in {WORKFLOW_REL}"));
    let block: Vec<&str> = lines.take_while(|l| !l.contains(end_marker)).collect();
    assert!(
        !block.is_empty(),
        "block `{start_marker}`..`{end_marker}` is empty"
    );
    let indent = block
        .iter()
        .filter(|l| !l.trim().is_empty())
        .map(|l| l.len() - l.trim_start().len())
        .min()
        .unwrap_or(0);
    block
        .iter()
        .map(|l| if l.len() >= indent { &l[indent..] } else { "" })
        .collect::<Vec<_>>()
        .join("\n")
}

fn normalization_script(workflow: &str) -> String {
    extract_block(workflow, BLOCK_START, BLOCK_END)
}

fn normalize(workflow: &str, raw: &str) -> String {
    let dir = tempfile::tempdir().expect("tempdir");
    fs::write(dir.path().join("fail.raw"), raw).expect("write fail.raw");
    let script = normalization_script(workflow);
    let status = Command::new("sh")
        .arg("-c")
        .arg(&script)
        .current_dir(dir.path())
        .status()
        .expect("spawn sh");
    assert!(status.success(), "normalization script failed: {status}");
    fs::read_to_string(dir.path().join("fail.norm")).expect("read fail.norm")
}

fn run_subset_selector(
    workflow: &str,
    head_report: &Value,
    metadata: &Value,
) -> (Value, Vec<String>, String) {
    let dir = tempfile::tempdir().expect("tempdir");
    let script_path = dir.path().join("subset-selector.py");
    let head_path = dir.path().join("head-report.json");
    let meta_path = dir.path().join("base-metadata.json");
    let plan_path = dir.path().join("subset-plan.json");
    let args_path = dir.path().join("subset-target-args.nul");
    let filter_path = dir.path().join("subset-filterset.txt");

    fs::write(
        &script_path,
        extract_block(workflow, ">>> subset-selector", "<<< subset-selector"),
    )
    .expect("write subset-selector.py");
    fs::write(
        &head_path,
        serde_json::to_string_pretty(head_report).expect("serialize head"),
    )
    .expect("write head");
    fs::write(
        &meta_path,
        serde_json::to_string_pretty(metadata).expect("serialize metadata"),
    )
    .expect("write metadata");

    let output = Command::new("python3")
        .arg("-I")
        .arg(&script_path)
        .args(["--head", head_path.to_str().unwrap()])
        .args(["--metadata", meta_path.to_str().unwrap()])
        .args(["--plan", plan_path.to_str().unwrap()])
        .args(["--target-args-nul", args_path.to_str().unwrap()])
        .args(["--filterset", filter_path.to_str().unwrap()])
        .output()
        .expect("spawn python3 subset-selector");
    assert!(
        output.status.success(),
        "subset-selector failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let plan: Value =
        serde_json::from_str(&fs::read_to_string(&plan_path).expect("read plan")).expect("json");
    let nul_bytes = fs::read(&args_path).expect("read target-args.nul");
    let nul_args: Vec<String> = nul_bytes
        .split(|&b| b == 0)
        .filter(|slice| !slice.is_empty())
        .map(|slice| String::from_utf8(slice.to_vec()).expect("utf8 arg"))
        .collect();
    let filterset = fs::read_to_string(&filter_path).expect("read filterset");
    (plan, nul_args, filterset)
}

fn run_junit_extract(
    workflow: &str,
    leg: &str,
    junit_xml: Option<&str>,
    exit_code: i32,
    subset_plan: Option<&Value>,
) -> Value {
    let dir = tempfile::tempdir().expect("tempdir");
    let norm_path = dir.path().join("normalize.sh");
    let script_path = dir.path().join("junit-extract.py");
    let junit_path = dir.path().join("junit.xml");
    let out_path = dir.path().join("report.json");
    let plan_path = dir.path().join("plan.json");

    fs::write(&norm_path, normalization_script(workflow)).expect("write normalize.sh");
    fs::write(
        &script_path,
        extract_block(workflow, ">>> junit-extract", "<<< junit-extract"),
    )
    .expect("write junit-extract.py");
    if let Some(xml) = junit_xml {
        fs::write(&junit_path, xml).expect("write junit.xml");
    }
    if let Some(plan) = subset_plan {
        fs::write(
            &plan_path,
            serde_json::to_string_pretty(plan).expect("serialize plan"),
        )
        .expect("write plan.json");
    }

    let mut cmd = Command::new("python3");
    cmd.arg("-I")
        .arg(&script_path)
        .args(["--leg", leg])
        .args(["--junit", junit_path.to_str().unwrap()])
        .args(["--exit-code", &exit_code.to_string()])
        .args(["--retries", "2"])
        .args(["--normalize-script", norm_path.to_str().unwrap()])
        .args(["--output", out_path.to_str().unwrap()]);
    if subset_plan.is_some() {
        cmd.args(["--subset-plan", plan_path.to_str().unwrap()]);
    }
    let output = cmd.output().expect("spawn python3 junit-extract");
    assert!(
        output.status.success(),
        "junit-extract failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_str(&fs::read_to_string(&out_path).expect("read report")).expect("json")
}

fn run_compare(workflow: &str, head: Option<&Value>, base: Option<&Value>) -> (Value, String) {
    let dir = tempfile::tempdir().expect("tempdir");
    let script_path = dir.path().join("attribution-compare.py");
    let head_path = dir.path().join("head-report.json");
    let base_path = dir.path().join("base-report.json");
    let summary_path = dir.path().join("summary.md");
    let json_path = dir.path().join("verdict.json");

    fs::write(
        &script_path,
        extract_block(
            workflow,
            ">>> attribution-compare",
            "<<< attribution-compare",
        ),
    )
    .expect("write attribution-compare.py");
    if let Some(h) = head {
        fs::write(
            &head_path,
            serde_json::to_string_pretty(h).expect("serialize head"),
        )
        .expect("write head");
    }
    if let Some(b) = base {
        fs::write(
            &base_path,
            serde_json::to_string_pretty(b).expect("serialize base"),
        )
        .expect("write base");
    }

    let output = Command::new("python3")
        .arg("-I")
        .arg(&script_path)
        .args(["--head", head_path.to_str().unwrap()])
        .args(["--base", base_path.to_str().unwrap()])
        .args(["--merge-base", "deadbeef0123456789"])
        .args(["--summary", summary_path.to_str().unwrap()])
        .args(["--json-out", json_path.to_str().unwrap()])
        .output()
        .expect("spawn python3 attribution-compare");
    assert!(
        output.status.success(),
        "attribution-compare must stay informational (exit 0), stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let verdict: Value =
        serde_json::from_str(&fs::read_to_string(&json_path).expect("read verdict")).expect("json");
    let summary = fs::read_to_string(&summary_path).expect("read summary");
    (verdict, summary)
}

// Same failure at two SHAs: every extracted line differs only in
// volatile tokens (duration, run counts, path prefix, line:col, hex,
// timestamp, thread id, ANSI, ordering, duplicates).
const BASE_LOG: &str = concat!(
    "     FAIL [   1.234s] ( 12/148) caduceus::queue::tests::drain_preserves_order\n",
    "  thread 'queue::tests::drain_preserves_order' (55246) panicked at src/queue/mod.rs:412:9:\n",
    "assertion failed: left == right at /home/runner/work/caduceus/caduceus/src/queue/mod.rs:412\n",
    "assertion failed: ptr 0x7f3a9c001000 mismatch (run 2026-12-22T08:49:00.123Z)\n",
);
const HEAD_LOG: &str = concat!(
    "assertion failed: ptr 0x7f3a9c009999 mismatch (run 2026-12-22T09:31:44.900Z)\n",
    "\u{1b}[31m     FAIL [   0.987s] (19/152) caduceus::queue::tests::drain_preserves_order\u{1b}[0m\n",
    "assertion failed: ptr 0x7f3a9c009999 mismatch (run 2026-12-22T09:31:44.900Z)\n",
    "assertion failed: left == right at /github/workspace/src/queue/mod.rs:517\n",
    "  thread 'queue::tests::drain_preserves_order' (91337) panicked at src/queue/mod.rs:517:3:\n",
);

#[test]
fn same_failure_normalizes_identically_across_shas() {
    let workflow = workflow_text();
    let base = normalize(&workflow, BASE_LOG);
    let head = normalize(&workflow, HEAD_LOG);
    assert!(!base.trim().is_empty(), "fixture must extract lines");
    assert_eq!(base, head, "same failure must yield the same signature");
    // A residual absolute path would be flagged unstable downstream.
    assert!(
        !base.contains("/home/") && !base.contains("/github/") && !base.contains("/tmp/"),
        "normalized output leaked an absolute path:\n{base}"
    );
}

#[test]
fn test_user_home_path_normalizes_identically_to_workspace_path() {
    let workflow = workflow_text();
    let workspace_line =
        "assertion failed: left == right at /github/workspace/src/queue/mod.rs:517\n";
    let ci_home_line =
        "assertion failed: left == right at /home/ci/target/debug/build/caduceus/out/gen.rs:88\n";
    let ci_cargo_line =
        "assertion failed: left == right at /home/ci/.cargo/registry/src/crate/lib.rs:14\n";

    let norm_ws = normalize(&workflow, workspace_line);
    let norm_home = normalize(&workflow, ci_home_line);
    let norm_cargo = normalize(&workflow, ci_cargo_line);

    assert_eq!(
        norm_home, norm_ws,
        "/home/ci/... path must normalize identically to /github/workspace/..."
    );
    assert_eq!(
        norm_cargo, norm_ws,
        "/home/ci/.cargo/... path must normalize identically to /github/workspace/..."
    );
    assert!(
        !norm_home.contains("/home/") && !norm_cargo.contains("/home/"),
        "normalized output leaked /home/ prefix:\n{norm_home}\n{norm_cargo}"
    );
}

#[test]
fn different_failures_do_not_collide() {
    let workflow = workflow_text();
    let other = concat!(
        "     FAIL [   2.010s] ( 12/148) caduceus::queue::tests::queue_stays_bounded\n",
        "assertion failed: queue stays bounded\n",
    );
    let base = normalize(&workflow, BASE_LOG);
    let different = normalize(&workflow, other);
    assert_ne!(base, different, "different failures must differ");
}

#[test]
fn empty_extraction_normalizes_to_empty() {
    let workflow = workflow_text();
    assert_eq!(normalize(&workflow, ""), "");
}

#[test]
fn duration_boundaries_are_exact_and_portable() {
    // Explicit non-word boundary + EOL pass keeps substitution portable
    // across GNU sed and BSD sed (BSD sed ignores `\b`).
    let workflow = workflow_text();
    let raw = concat!(
        "waited 100seconds for queue2s_ready\n",
        "took 5min flat\n",
        "elapsed 1.234s\n",
    );
    let norm = normalize(&workflow, raw);
    assert!(
        norm.contains("100seconds"),
        "mid-word digit+unit must survive normalization:\n{norm}"
    );
    assert!(
        norm.contains("queue2s_ready"),
        "digit+unit before an underscore must survive normalization:\n{norm}"
    );
    assert!(
        !norm.contains("5min"),
        "mid-line duration must be stripped:\n{norm}"
    );
    assert!(
        !norm.contains("1.234s"),
        "end-of-line duration must be stripped:\n{norm}"
    );
}

fn assert_event_head_resolution(workflow: &str) {
    let doc: Value = serde_yaml::from_str(workflow).expect("parse attribution workflow");
    let jobs = &doc["jobs"];
    let resolver = &jobs["resolve"]["steps"][1];
    let head = "${{ github.event.pull_request.head.sha }}";
    assert_eq!(resolver["env"]["PR_HEAD"], head);
    assert_eq!(jobs["test-head"]["steps"][1]["with"]["ref"], head);

    // A later PR tip merges the base, changing its merge-base while the event stays fixed.
    let dir = tempfile::tempdir().unwrap();
    let script = resolver["run"].as_str().expect("merge-base step");
    fs::write(dir.path().join("resolve.sh"), script).unwrap();
    let output = Command::new("bash")
        .current_dir(dir.path())
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap())
        .env("HOME", dir.path())
        .env("TMPDIR", dir.path())
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_ALLOW_PROTOCOL", "file")
        .env("GITHUB_OUTPUT", "result")
        .env("PR_NUMBER", "1")
        .arg("-ec")
        .arg(
            r#"
git init -q
git config user.name ci
git config user.email ci@example.invalid
tree=$(git mktree </dev/null)
root=$(git commit-tree "$tree" -m root)
base=$(git commit-tree "$tree" -p "$root" -m base)
PR_HEAD=$(git commit-tree "$tree" -p "$root" -m event)
export PR_HEAD
moved=$(git commit-tree "$tree" -p "$PR_HEAD" -p "$base" -m moved)
git update-ref HEAD "$base"
for tip in "$PR_HEAD" "$moved" "$base"; do
    git update-ref refs/pull/1/head "$tip"
    git init -q "$tip"
    cd "$tip"
    git remote add origin ..
    git fetch -q origin HEAD
    git update-ref HEAD "$base"
    if [[ "$tip" == "$base" ]]; then
        if bash ../resolve.sh; then exit 1; fi
        [[ ! -s result ]]
    else
        bash ../resolve.sh
        [[ "$(<result)" == "merge_base=$root" ]]
    fi
    cd ..
done
"#,
        )
        .output()
        .expect("run merge-base resolver");
    assert!(output.status.success(), "event head resolution: {output:?}");
}

#[test]
fn workflow_keeps_hardened_shape() {
    let workflow = workflow_text();
    assert!(workflow.contains("pull_request_target"), "trigger drifted");
    assert_eq!(
        workflow.matches("permissions:").count(),
        1,
        "exactly one workflow-level permissions block may exist"
    );
    assert!(
        workflow.contains("permissions:\n  contents: read"),
        "permissions must stay contents: read"
    );
    assert!(
        !workflow.contains("secrets."),
        "no secrets may be referenced under pull_request_target"
    );
    assert!(
        !workflow.contains("ubuntu-latest"),
        "runner label must stay pinned"
    );
    assert_eq!(
        workflow.matches("runs-on: ubuntu-24.04").count(),
        4,
        "all four jobs (resolve, test-head, test-base, compare) must pin ubuntu-24.04"
    );
    assert_eq!(
        workflow.matches(PINNED_CONTAINER).count(),
        2,
        "both test-head and test-base must keep the pinned container digest"
    );
    assert_event_head_resolution(&workflow);
    for action in [
        "actions/checkout@",
        "actions/upload-artifact@",
        "actions/download-artifact@",
    ] {
        assert!(workflow.contains(action), "missing pinned action: {action}");
        assert!(
            !workflow.contains(&format!("{action}v")),
            "mutable tag pin for {action} - pin the full commit SHA"
        );
    }
    let mut from = 0;
    let mut checkouts = 0;
    while let Some(pos) = workflow[from..].find("actions/checkout@") {
        let at = from + pos;
        let window = &workflow[at..(at + 250).min(workflow.len())];
        assert!(
            window.contains("persist-credentials: false"),
            "checkout without persist-credentials: false near:\n{window}"
        );
        checkouts += 1;
        from = at + 1;
    }
    assert_eq!(
        checkouts, 3,
        "expected resolve, test-head, and test-base checkouts"
    );
    let trigger_section = workflow
        .split("\npermissions:\n")
        .next()
        .expect("permissions section missing");
    assert!(
        trigger_section.contains("types: [labeled]"),
        "trigger types must be label-gated via types: [labeled]"
    );
    for removed in ["opened", "synchronize", "reopened", "ready_for_review"] {
        assert!(
            !trigger_section.contains(removed),
            "trigger section must not include removed PR event type: {removed}"
        );
    }
    for ignored in [
        "'**.md'",
        "'.github/ISSUE_TEMPLATE/**'",
        "'CODE_OF_CONDUCT.md'",
        "'LICENSE'",
    ] {
        assert!(
            workflow.contains(ignored),
            "missing docs/community paths-ignore entry: {ignored}"
        );
    }
    assert_eq!(
        workflow
            .matches("github.event.label.name == 'repro-attribution'")
            .count(),
        4,
        "all four jobs must carry the repro-attribution label guard"
    );
    assert!(
        !workflow.contains("cargo install"),
        "cargo-nextest must come from a verified prebuilt binary, never `cargo install`"
    );
    assert!(
        workflow.contains("NEXTEST_VERSION:") && workflow.contains("NEXTEST_SHA256:"),
        "prebuilt cargo-nextest version and SHA-256 must be pinned"
    );
    assert_eq!(
        workflow.matches("sha256sum -c -").count(),
        2,
        "both test legs must verify the cargo-nextest tarball checksum"
    );
    assert!(
        workflow.contains("needs.test-head.outputs.has_failures == 'true'"),
        "test-base must be skipped when head has no failures"
    );
    let base_section = workflow
        .split("\n  test-base:\n")
        .nth(1)
        .expect("test-base job missing")
        .split("\n  compare:\n")
        .next()
        .expect("compare job missing");
    assert!(
        !base_section.contains("--all-targets"),
        "test-base must never run the full suite with --all-targets"
    );
    assert!(
        base_section.contains("-E \"$FILTERSET\""),
        "test-base must filter with the binary-scoped filterset"
    );
}

#[test]
fn workflow_enforces_non_root_test_phase_boundary() {
    let workflow = workflow_text();
    assert_eq!(
        workflow
            .matches("useradd --create-home --uid 1000 ci")
            .count(),
        2,
        "both test-head and test-base must create the unprivileged ci user"
    );
    assert_eq!(
        workflow.matches("chown -R ci:ci /home/ci").count(),
        2,
        "ownership handover must target only /home/ci in both test legs"
    );
    assert!(
        !workflow.contains("chown -R ci:ci \"$GITHUB_WORKSPACE\""),
        "workspace (including .git and .github) must remain root-owned and read-only to ci"
    );
    assert!(
        !workflow.contains("chown -R ci:ci \"${CARGO_HOME"),
        "system CARGO_HOME must remain root-owned and read-only to ci"
    );
    // Every `cargo nextest run` invocation must sit inside a `runuser -u ci --` command.
    let mut nextest_runs = 0;
    let lines: Vec<&str> = workflow.lines().collect();
    for (idx, line) in lines.iter().enumerate() {
        if line.contains("cargo nextest run") {
            nextest_runs += 1;
            let start = idx.saturating_sub(6);
            let window = lines[start..=idx].join("\n");
            assert!(
                window.contains("runuser -u ci --"),
                "`cargo nextest run` at line {} must execute via `runuser -u ci --`:\n{window}",
                idx + 1
            );
        }
    }
    assert_eq!(
        nextest_runs, 2,
        "expected one `cargo nextest run` in test-head and one in test-base"
    );
    assert_eq!(
        workflow
            .matches(
                "runuser -u ci -- git config --global --add safe.directory \"$GITHUB_WORKSPACE\""
            )
            .count(),
        2,
        "safe.directory must be configured for ci because .git stays root-owned"
    );
}

#[test]
fn workflow_stages_helpers_root_owned_and_runs_python_isolated() {
    let workflow = workflow_text();
    let helper_dir = "/usr/local/libexec/repro-attribution";

    assert!(
        !workflow.contains("python3 /tmp/"),
        "never invoke python3 on scripts in world-writable /tmp"
    );
    for forbidden in [
        "/tmp/repro-nextest.toml",
        "/tmp/normalize.sh",
        "/tmp/junit-extract.py",
        "/tmp/subset-selector.py",
        "/tmp/attribution-compare.py",
        "/tmp/test.log",
        "/tmp/base-metadata.json",
        "/tmp/subset-plan.json",
        "/tmp/subset-target-args.nul",
        "/tmp/subset-filterset.txt",
        "/tmp/no-junit.xml",
    ] {
        assert!(
            !workflow.contains(forbidden),
            "helper or runtime artifact must not live in world-writable /tmp: {forbidden}"
        );
    }

    assert_eq!(
        workflow
            .matches("install -d -m 0755 -o root -g root /usr/local/libexec/repro-attribution")
            .count(),
        3,
        "test-head, test-base, and compare must create root-owned helper directory {helper_dir}"
    );
    for (path, expected_min) in [
        (format!("{helper_dir}/repro-nextest.toml"), 4),
        (format!("{helper_dir}/normalize.sh"), 4),
        (format!("{helper_dir}/junit-extract.py"), 4),
        (format!("{helper_dir}/subset-selector.py"), 2),
        (format!("{helper_dir}/attribution-compare.py"), 2),
    ] {
        let count = workflow.matches(&path).count();
        assert!(
            count >= expected_min,
            "expected {path} to be staged and referenced at least {expected_min} times, found {count}"
        );
    }
    assert_eq!(
        workflow.matches("/home/ci/work/test.log").count(),
        2,
        "test-head and test-base must capture test.log under ci-owned /home/ci/work"
    );

    // Every `python3` execution must pass `-I` (isolated mode) and never execute
    // a script located in `/tmp` or `/home/ci`.
    let mut python_invocations = 0usize;
    for (idx, line) in workflow.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with("- name:") {
            continue;
        }
        let tokens: Vec<&str> = trimmed.split_whitespace().collect();
        for (pos, &tok) in tokens.iter().enumerate() {
            if tok != "python3" {
                continue;
            }
            // Skip `apt-get install ... python3` package arguments.
            let prev_is_pkg_arg = pos > 0
                && !tokens[pos - 1].contains('=')
                && !matches!(tokens[pos - 1], "sudo" | "env" | "&&" | "||" | "|" | ";");
            if prev_is_pkg_arg {
                continue;
            }
            python_invocations += 1;
            let next = tokens.get(pos + 1).copied().unwrap_or("");
            assert_eq!(
                next,
                "-I",
                "python3 invocation at line {} must use isolated mode (`python3 -I`): {trimmed}",
                idx + 1
            );
            let target = tokens.get(pos + 2).copied().unwrap_or("");
            assert!(
                !target.starts_with("/tmp/") && !target.starts_with("/home/ci/"),
                "python3 invocation at line {} must not execute scripts from /tmp or /home/ci: {trimmed}",
                idx + 1
            );
        }
    }
    assert_eq!(
        python_invocations, 6,
        "expected 6 python3 -I invocations across test-head, test-base, and compare"
    );

    // Confirm `-I` blocks a planted stdlib-shadowing `json.py` in script dir, cwd, and PYTHONPATH.
    let dir = tempfile::tempdir().expect("tempdir");
    fs::write(
        dir.path().join("json.py"),
        "raise SystemExit('poisoned json.py executed')\n",
    )
    .expect("write poisoned json.py");
    let probe = dir.path().join("probe.py");
    fs::write(&probe, "import json\nprint(json.dumps({'ok': True}))\n").expect("write probe.py");
    let out = Command::new("python3")
        .arg("-I")
        .arg(&probe)
        .current_dir(dir.path())
        .env("PYTHONPATH", dir.path())
        .output()
        .expect("spawn python3 -I probe");
    assert!(
        out.status.success(),
        "python3 -I must ignore poisoned json.py, stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).trim(),
        r#"{"ok": true}"#
    );
}

#[test]
fn head_and_base_embedded_blocks_stay_in_sync() {
    let workflow = workflow_text();
    assert_eq!(
        extract_block(&workflow, BLOCK_START, BLOCK_END),
        extract_block(
            &workflow,
            ">>> signature-normalization-base",
            "<<< signature-normalization-base"
        ),
        "head and base signature normalization blocks must stay byte-identical"
    );
    assert_eq!(
        extract_block(&workflow, ">>> junit-extract", "<<< junit-extract"),
        extract_block(
            &workflow,
            ">>> junit-extract-base",
            "<<< junit-extract-base"
        ),
        "head and base JUnit extraction blocks must stay byte-identical"
    );
}

#[test]
fn subset_selector_builds_binary_scoped_filterset_with_escaping() {
    let workflow = workflow_text();
    let metadata = json!({
        "packages": [
            {
                "name": "caduceus",
                "targets": [
                    { "name": "caduceus", "kind": ["lib"], "test": true },
                    { "name": "caduceus", "kind": ["bin"], "test": true },
                    { "name": "pool_test", "kind": ["test"], "test": true },
                    { "name": "drain_test", "kind": ["test"], "test": true }
                ]
            }
        ]
    });
    let head_report = json!({
        "failed": [
            { "binary_id": "caduceus", "test_name": "queue::tests::drain(1, 2)\\a/b" },
            { "binary_id": "caduceus::pool_test", "test_name": "pool_limits" },
            { "binary_id": "caduceus::bin/caduceus", "test_name": "cli::parse_flags" },
            { "binary_id": "caduceus::added_integration_test", "test_name": "brand_new" }
        ]
    });

    let (plan, nul_args, filterset) = run_subset_selector(&workflow, &head_report, &metadata);

    let expected_args = vec![
        "--bin".to_string(),
        "caduceus".to_string(),
        "--lib".to_string(),
        "--test".to_string(),
        "pool_test".to_string(),
    ];
    assert_eq!(nul_args, expected_args);
    assert_eq!(
        plan["target_args"],
        json!(["--bin", "caduceus", "--lib", "--test", "pool_test"])
    );
    assert!(
        !nul_args
            .iter()
            .any(|a| a == "drain_test" || a == "--all-targets"),
        "unaffected binaries must never be scheduled for base compilation: {nul_args:?}"
    );

    // Nextest `=string` escapes `\`, `/`, `)`, `,` — never `(`.
    let expected_filterset = concat!(
        "(binary_id(=caduceus) & test(=queue::tests::drain(1\\, 2\\)\\\\a\\/b))",
        " | ",
        "(binary_id(=caduceus::bin\\/caduceus) & test(=cli::parse_flags))",
        " | ",
        "(binary_id(=caduceus::pool_test) & test(=pool_limits))"
    );
    assert_eq!(filterset, expected_filterset);
    assert_eq!(plan["filterset"], json!(expected_filterset));
    assert_eq!(
        plan["absent_binaries"],
        json!([
            { "binary_id": "caduceus::added_integration_test", "test_name": "brand_new" }
        ])
    );
}

#[test]
fn subset_selector_emits_empty_filterset_when_all_failed_binaries_absent_at_base() {
    let workflow = workflow_text();
    let metadata = json!({
        "packages": [
            {
                "name": "caduceus",
                "targets": [
                    { "name": "caduceus", "kind": ["lib"], "test": true }
                ]
            }
        ]
    });
    let head_report = json!({
        "failed": [
            { "binary_id": "caduceus::brand_new_test", "test_name": "only_new" }
        ]
    });

    let (plan, nul_args, filterset) = run_subset_selector(&workflow, &head_report, &metadata);
    assert!(
        filterset.is_empty(),
        "expected empty filterset: {filterset}"
    );
    assert!(nul_args.is_empty(), "expected no target_args: {nul_args:?}");
    assert_eq!(
        plan["absent_binaries"],
        json!([{ "binary_id": "caduceus::brand_new_test", "test_name": "only_new" }])
    );
}

#[test]
fn junit_extract_handles_pass_fail_flaky_and_build_failure() {
    let workflow = workflow_text();
    let head_junit = r#"<?xml version="1.0" encoding="UTF-8"?>
<testsuites name="nextest-run" tests="3" failures="1" errors="0">
  <testsuite name="caduceus::pool_test" tests="3" failures="1" errors="0">
    <testcase name="passes_cleanly" classname="caduceus::pool_test" time="0.01"/>
    <testcase name="flaky_on_head" classname="caduceus::pool_test" time="0.02">
      <flakyFailure type="test failure">thread 'flaky_on_head' panicked at tests/pool.rs:9:5:</flakyFailure>
    </testcase>
    <testcase name="fails_consistently" classname="caduceus::pool_test" time="0.03">
      <failure type="test failure">thread 'fails_consistently' (411) panicked at /home/ci/src/pool.rs:42:9:
assertion `left == right` failed
  left: 4
 right: 5</failure>
      <system-out>test fails_consistently ... FAILED
test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 18 filtered out; finished in 0.01s</system-out>
    </testcase>
  </testsuite>
</testsuites>"#;

    let base_junit_same = r#"<?xml version="1.0" encoding="UTF-8"?>
<testsuites name="nextest-run" tests="1" failures="1" errors="0">
  <testsuite name="caduceus::pool_test" tests="1" failures="1" errors="0">
    <testcase name="fails_consistently" classname="caduceus::pool_test" time="0.04">
      <failure type="test failure">thread 'fails_consistently' (999) panicked at /github/workspace/src/pool.rs:101:3:
assertion `left == right` failed
  left: 4
 right: 5</failure>
      <system-out>test fails_consistently ... FAILED
test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 16 filtered out; finished in 0.02s</system-out>
    </testcase>
  </testsuite>
</testsuites>"#;

    let base_junit_changed = r#"<?xml version="1.0" encoding="UTF-8"?>
<testsuites name="nextest-run" tests="1" failures="1" errors="0">
  <testsuite name="caduceus::pool_test" tests="1" failures="1" errors="0">
    <testcase name="fails_consistently" classname="caduceus::pool_test" time="0.04">
      <failure type="test failure">thread 'fails_consistently' (999) panicked at /github/workspace/src/pool.rs:101:3:
assertion `left == right` failed
  left: 99
 right: 5</failure>
    </testcase>
  </testsuite>
</testsuites>"#;

    let head = run_junit_extract(&workflow, "head", Some(head_junit), 100, None);
    assert_eq!(head["build_failed"], json!(false));
    assert_eq!(head["passed_count"], json!(1));
    assert_eq!(head["failed"].as_array().unwrap().len(), 1);
    assert_eq!(head["flaky"].as_array().unwrap().len(), 1);
    assert_eq!(head["failed"][0]["unstable"], json!(false));

    let base_same = run_junit_extract(&workflow, "base", Some(base_junit_same), 100, None);
    assert_eq!(base_same["build_failed"], json!(false));
    assert_eq!(
        head["failed"][0]["sig"], base_same["results"][0]["sig"],
        "same failure across /home/ci vs /github/workspace and differing filtered-out counts must match"
    );

    let base_changed = run_junit_extract(&workflow, "base", Some(base_junit_changed), 100, None);
    assert_ne!(
        head["failed"][0]["sig"], base_changed["results"][0]["sig"],
        "changed failure assertion values must yield a different signature"
    );

    let build_err = run_junit_extract(&workflow, "base", None, 101, None);
    assert_eq!(build_err["build_failed"], json!(true));

    let zero_match = run_junit_extract(&workflow, "base", None, 0, None);
    assert_eq!(zero_match["build_failed"], json!(false));
    assert_eq!(zero_match["matched_count"], json!(0));
}

#[test]
fn compare_classifies_all_five_verdict_classes() {
    let workflow = workflow_text();
    let head = json!({
        "leg": "head",
        "exit_code": 100,
        "build_failed": false,
        "junit_present": true,
        "total_tests": 10,
        "passed_count": 2,
        "flaky": [
            { "binary_id": "caduceus", "test_name": "head_flaky_test", "outcome": "flaky", "sig": null, "unstable": false }
        ],
        "failed": [
            { "binary_id": "caduceus::a_test", "test_name": "pre_existing", "outcome": "fail", "sig": "aaa111", "unstable": false },
            { "binary_id": "caduceus::a_test", "test_name": "new_regression", "outcome": "fail", "sig": "bbb222", "unstable": false },
            { "binary_id": "caduceus::a_test", "test_name": "base_flaky", "outcome": "fail", "sig": "ccc333", "unstable": false },
            { "binary_id": "caduceus::a_test", "test_name": "error_changed", "outcome": "fail", "sig": "ddd444", "unstable": false },
            { "binary_id": "caduceus::a_test", "test_name": "added_in_existing_bin", "outcome": "fail", "sig": "eee555", "unstable": false },
            { "binary_id": "caduceus::added_bin", "test_name": "added_in_new_bin", "outcome": "fail", "sig": "fff666", "unstable": false },
            { "binary_id": "caduceus::a_test", "test_name": "unstable_sig", "outcome": "fail", "sig": "ggg777", "unstable": true }
        ]
    });
    let base = json!({
        "leg": "base",
        "exit_code": 100,
        "build_failed": false,
        "junit_present": true,
        "matched_count": 5,
        "absent_binaries": [
            { "binary_id": "caduceus::added_bin", "test_name": "added_in_new_bin" }
        ],
        "results": [
            { "binary_id": "caduceus::a_test", "test_name": "pre_existing", "outcome": "fail", "sig": "aaa111", "unstable": false },
            { "binary_id": "caduceus::a_test", "test_name": "new_regression", "outcome": "pass", "sig": null, "unstable": false },
            { "binary_id": "caduceus::a_test", "test_name": "base_flaky", "outcome": "flaky", "sig": null, "unstable": false },
            { "binary_id": "caduceus::a_test", "test_name": "error_changed", "outcome": "fail", "sig": "zzz999", "unstable": false },
            { "binary_id": "caduceus::a_test", "test_name": "unstable_sig", "outcome": "fail", "sig": "ggg777", "unstable": false }
        ]
    });

    let (verdict, summary) = run_compare(&workflow, Some(&head), Some(&base));
    let mut by_test = BTreeMap::new();
    for item in verdict["items"].as_array().unwrap() {
        by_test.insert(
            item["test_name"].as_str().unwrap().to_string(),
            item["classification"].as_str().unwrap().to_string(),
        );
    }

    assert_eq!(
        by_test.get("pre_existing").map(String::as_str),
        Some("PRE-EXISTING")
    );
    assert_eq!(
        by_test.get("new_regression").map(String::as_str),
        Some("NEW")
    );
    assert_eq!(
        by_test.get("head_flaky_test").map(String::as_str),
        Some("FLAKY")
    );
    assert_eq!(by_test.get("base_flaky").map(String::as_str), Some("FLAKY"));
    assert_eq!(
        by_test.get("error_changed").map(String::as_str),
        Some("ERROR-CHANGED")
    );
    assert_eq!(
        by_test.get("added_in_existing_bin").map(String::as_str),
        Some("UNKNOWN")
    );
    assert_eq!(
        by_test.get("added_in_new_bin").map(String::as_str),
        Some("UNKNOWN")
    );
    assert_eq!(
        by_test.get("unstable_sig").map(String::as_str),
        Some("UNKNOWN")
    );

    assert_eq!(verdict["counts"]["PRE-EXISTING"], json!(1));
    assert_eq!(verdict["counts"]["NEW"], json!(1));
    assert_eq!(verdict["counts"]["FLAKY"], json!(2));
    assert_eq!(verdict["counts"]["ERROR-CHANGED"], json!(1));
    assert_eq!(verdict["counts"]["UNKNOWN"], json!(3));
    assert!(summary.contains("Informational only"));
}

#[test]
fn compare_classifies_base_build_failure_and_missing_base_as_unknown_never_new() {
    let workflow = workflow_text();
    let head = json!({
        "leg": "head",
        "exit_code": 100,
        "build_failed": false,
        "junit_present": true,
        "total_tests": 2,
        "passed_count": 0,
        "flaky": [],
        "failed": [
            { "binary_id": "caduceus::a_test", "test_name": "t1", "outcome": "fail", "sig": "111", "unstable": false },
            { "binary_id": "caduceus::b_test", "test_name": "t2", "outcome": "fail", "sig": "222", "unstable": false }
        ]
    });
    let base_build_failed = json!({
        "leg": "base",
        "exit_code": 101,
        "build_failed": true,
        "junit_present": false,
        "matched_count": 0,
        "absent_binaries": [],
        "results": []
    });

    let (v_build, _) = run_compare(&workflow, Some(&head), Some(&base_build_failed));
    assert_eq!(v_build["counts"]["UNKNOWN"], json!(2));
    assert_eq!(v_build["counts"]["NEW"], json!(0));

    let (v_missing, _) = run_compare(&workflow, Some(&head), None);
    assert_eq!(v_missing["counts"]["UNKNOWN"], json!(2));
    assert_eq!(v_missing["counts"]["NEW"], json!(0));
}

#[test]
fn compare_reports_clean_pass_when_head_is_green_and_base_skipped() {
    let workflow = workflow_text();
    let head = json!({
        "leg": "head",
        "exit_code": 0,
        "build_failed": false,
        "junit_present": true,
        "total_tests": 4758,
        "passed_count": 4758,
        "flaky": [],
        "failed": []
    });

    let (verdict, summary) = run_compare(&workflow, Some(&head), None);
    assert_eq!(verdict["base_skipped"], json!(true));
    assert!(
        verdict["headline"]
            .as_str()
            .unwrap()
            .contains("PASS at head"),
        "unexpected headline: {}",
        verdict["headline"]
    );
    assert!(
        summary.contains("no base attribution needed"),
        "summary must state no base attribution was needed:\n{summary}"
    );
}

#[test]
fn compare_reports_unknown_when_head_build_fails() {
    let workflow = workflow_text();
    let head = json!({
        "leg": "head",
        "exit_code": 101,
        "build_failed": true,
        "junit_present": false,
        "total_tests": 0,
        "passed_count": 0,
        "flaky": [],
        "failed": []
    });

    let (verdict, summary) = run_compare(&workflow, Some(&head), None);
    assert_eq!(verdict["base_skipped"], json!(true));
    assert!(
        verdict["headline"].as_str().unwrap().starts_with("UNKNOWN"),
        "head build failure must report UNKNOWN:\n{summary}"
    );
}
