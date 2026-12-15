//! Static-lane tests (Phase 1 §1.1 companion): rule hits, tier
//! handling, redaction, caps, and determinism.

use caduceus::review::engine::prep::{AddedLine, ChangedFile, PrepBundle};
use caduceus::review::engine::static_analysis::run_static;
use caduceus::review::{RepositoryId, ReviewTarget, Severity};

fn bundle_with(path: &str, lines: Vec<(u32, &str)>) -> PrepBundle {
    PrepBundle {
        schema_version: 1,
        target: ReviewTarget {
            repository: RepositoryId {
                owner: "test-owner".to_string(),
                repo: "test-repo".to_string(),
            },
            pull_request: 7,
            head_sha: "a".repeat(40),
            base_sha: "b".repeat(40),
            base_ref: "main".to_string(),
            merge_base: "c".repeat(40),
        },
        pr_title: String::new(),
        pr_body: String::new(),
        discussion: String::new(),
        changed_files: vec![ChangedFile {
            path: path.to_string(),
            orig_path: None,
            status: 'M',
            diff: String::new(),
            added_lines: lines
                .into_iter()
                .map(|(line, text)| AddedLine {
                    line,
                    text: text.to_string(),
                })
                .collect(),
        }],
        skipped_files: vec![],
        prior_findings: vec![],
    }
}

#[test]
fn merge_conflict_marker_is_tier_a_blocking() {
    let bundle = bundle_with(
        "src/main.rs",
        vec![
            (12, "<<<<<<< HEAD"),
            (40, "======="),
            (44, ">>>>>>> feature"),
        ],
    );
    let report = run_static(&bundle);
    assert_eq!(report.findings.len(), 3, "findings: {:?}", report.findings);
    assert!(report
        .findings
        .iter()
        .all(|f| f.severity == Severity::Blocking
            && f.source_finder == "static:core/merge-conflict-marker"
            && f.verifier.is_none()));
    assert_eq!(report.files_scanned, 1);
    assert_eq!(report.hits_dropped, 0);
}

#[test]
fn private_key_block_redacts_the_match() {
    let bundle = bundle_with(
        "src/config.rs",
        vec![(3, "const KEY: &str = \"-----BEGIN RSA PRIVATE KEY-----\";")],
    );
    let report = run_static(&bundle);
    assert_eq!(report.findings.len(), 1);
    let finding = &report.findings[0];
    assert_eq!(finding.severity, Severity::Blocking);
    let snippet = &finding.evidence[0].snippet;
    assert!(snippet.contains("«redacted»"), "snippet: {snippet}");
    assert!(
        !snippet.contains("BEGIN RSA"),
        "snippet leaked key header: {snippet}"
    );
}

#[test]
fn cloud_credential_and_assignment_are_tier_b_warnings() {
    let bundle = bundle_with(
        "src/config.rs",
        vec![
            (5, "let key = \"AKIAIOSFODNN7EXAMPLE\";"),
            (9, "let api_key = \"sk-live-1234567890\";"),
        ],
    );
    let report = run_static(&bundle);
    assert_eq!(report.findings.len(), 2, "findings: {:?}", report.findings);
    assert!(report
        .findings
        .iter()
        .all(|f| f.severity == Severity::Warning));
    for finding in &report.findings {
        let snippet = &finding.evidence[0].snippet;
        assert!(
            !snippet.contains("AKIAIOSFODNN7EXAMPLE"),
            "snippet: {snippet}"
        );
        assert!(
            !snippet.contains("sk-live-1234567890"),
            "snippet: {snippet}"
        );
    }
}

#[test]
fn tier_b_in_test_paths_downgrades_to_suggestion() {
    let bundle = bundle_with(
        "tests/config_test.rs",
        vec![(5, "let password = \"hunter2hunter2\";")],
    );
    let report = run_static(&bundle);
    assert_eq!(report.findings.len(), 1);
    assert_eq!(report.findings[0].severity, Severity::Suggestion);
}

#[test]
fn comment_lines_and_env_lookups_do_not_hit() {
    let bundle = bundle_with(
        "src/config.rs",
        vec![
            (1, "// let api_key = \"sk-live-1234567890\";"),
            (2, "# password = \"hunter2hunter2\""),
            (3, "let api_key = std::env::var(\"API_KEY\")?;"),
            (4, "println!(\"hello world\");"),
        ],
    );
    let report = run_static(&bundle);
    assert!(
        report.findings.is_empty(),
        "findings: {:?}",
        report.findings
    );
}

#[test]
fn per_rule_per_file_cap_counts_drops() {
    let owned: Vec<(u32, String)> = (1..=8).map(|n| (n, "<<<<<<< HEAD".to_string())).collect();
    let lines: Vec<(u32, &str)> = owned.iter().map(|(n, text)| (*n, text.as_str())).collect();
    let bundle = bundle_with("src/main.rs", lines);
    let report = run_static(&bundle);
    assert_eq!(report.findings.len(), 5, "findings: {:?}", report.findings);
    assert_eq!(report.hits_dropped, 3);
}

#[test]
fn output_is_deterministic_under_line_reordering() {
    let a = bundle_with(
        "src/main.rs",
        vec![
            (9, "<<<<<<< HEAD"),
            (2, "let password = \"hunter2hunter2\";"),
        ],
    );
    let b = bundle_with(
        "src/main.rs",
        vec![
            (2, "let password = \"hunter2hunter2\";"),
            (9, "<<<<<<< HEAD"),
        ],
    );
    let ra = run_static(&a);
    let rb = run_static(&b);
    assert_eq!(ra.findings, rb.findings);
    // Blocking sorts before warning regardless of input order.
    assert_eq!(ra.findings[0].severity, Severity::Blocking);
}

#[test]
fn empty_bundle_yields_empty_report() {
    let bundle = bundle_with("src/main.rs", vec![]);
    let report = run_static(&bundle);
    assert!(report.findings.is_empty());
    assert_eq!(report.files_scanned, 0);
}
