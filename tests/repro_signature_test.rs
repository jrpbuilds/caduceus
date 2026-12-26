//! Fixture tests for the repro-attribution signature normalization.
//!
//! The normalization block is extracted from the workflow file at test
//! time, so the bytes exercised here are the bytes that ship. The
//! invariant under test: the same failure observed at two SHAs differs
//! only in volatile tokens (durations, paths, source locations, hex
//! addresses, timestamps, ordering) and must normalize identically,
//! while genuinely different failures must not collide.

use std::fs;
use std::path::PathBuf;
use std::process::Command;

const WORKFLOW_REL: &str = ".github/workflows/repro-attribution.yml";
const BLOCK_START: &str = ">>> signature-normalization";
const BLOCK_END: &str = "<<< signature-normalization";

fn workflow_text() -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(WORKFLOW_REL);
    fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
}

fn normalization_script(workflow: &str) -> String {
    let mut lines = workflow.lines();
    lines
        .by_ref()
        .position(|l| l.contains(BLOCK_START))
        .unwrap_or_else(|| panic!("start marker missing in {WORKFLOW_REL}"));
    let block: Vec<&str> = lines
        .take_while(|l| !l.contains(BLOCK_END))
        .filter(|l| !l.trim().is_empty())
        .collect();
    assert!(!block.is_empty(), "normalization block is empty");
    // Strip the YAML literal-block indentation shared by every line.
    let indent = block
        .iter()
        .map(|l| l.len() - l.trim_start().len())
        .min()
        .unwrap_or(0);
    block
        .iter()
        .map(|l| &l[indent..])
        .collect::<Vec<_>>()
        .join("\n")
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
    // The workflow treats a non-zero exit with an empty normalized
    // signature as unstable; keep that precondition visible here.
    let workflow = workflow_text();
    assert_eq!(normalize(&workflow, ""), "");
}

#[test]
fn duration_boundaries_are_exact_and_portable() {
    // Pin the duration substitution's boundary semantics on any sed:
    // real duration tokens (mid-line and at end-of-line) are stripped,
    // while digit+unit sequences that are part of a larger word
    // survive. The workflow implements this with an explicit
    // non-word separator (reinserted) plus an end-of-line pass
    // because `\b` is a GNU extension that BSD sed ignores.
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
        3,
        "all jobs must pin ubuntu-24.04"
    );
    assert!(
        workflow.contains("refs/pull/") && workflow.contains("merge-base"),
        "merge-base must be computed from the PR ref, never base tip"
    );
    // A privileged pull_request_target workflow must pin actions to
    // full commit SHAs, never mutable major-version tags.
    for action in [
        "actions/checkout@",
        "actions/upload-artifact@",
        "actions/download-artifact@",
    ] {
        let pinned = workflow.contains(action);
        assert!(pinned, "missing pinned action: {action}");
        assert!(
            !workflow.contains(&format!("{action}v")),
            "mutable tag pin for {action} - pin the full commit SHA"
        );
    }
    // Every checkout must refuse to persist credentials.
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
    assert!(checkouts >= 2, "expected resolve and test checkouts");
    assert!(
        workflow.contains("types: [opened, synchronize, reopened, ready_for_review]"),
        "trigger types must include ready_for_review so undrafted PRs run attribution"
    );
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
            .matches("github.event.pull_request.draft == false || github.event.action == 'ready_for_review'")
            .count(),
        3,
        "all three jobs must carry the draft/ready_for_review guard"
    );
}
