//! Static-lane tests: rule hits, tier
//! handling, redaction, caps, and determinism.

use caduceus::review::engine::prep::{AddedLine, ChangedFile, PrepBundle};
use caduceus::review::engine::static_analysis::run_static;
use caduceus::review::{Category, GateStratum, RepositoryId, ReviewTarget, Severity};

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
fn security_rule_in_test_path_is_suppressed_not_downgraded() {
    let bundle = bundle_with(
        "tests/config_test.rs",
        vec![(5, "let password = \"hunter2hunter2\";")],
    );
    let report = run_static(&bundle);
    assert_eq!(
        report.findings.len(),
        0,
        "test-path security hit is suppressed: {:?}",
        report.findings
    );
    assert_eq!(report.suppressed_drops.len(), 1);
    let drop = &report.suppressed_drops[0];
    assert_eq!(drop.reason, "test_fixture_secret_allowlisted");
    assert_eq!(
        drop.source_finder.as_deref(),
        Some("static:core/credential-assignment")
    );
    assert_eq!(drop.severity, Some(Severity::Warning));
    assert_eq!(drop.category.as_deref(), Some("security"));
    assert_eq!(drop.confidence, Some(85));
    assert_eq!(drop.path.as_deref(), Some("tests/config_test.rs"));
    assert_eq!(drop.line, Some(5));
    assert_eq!(drop.count, 1);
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

/// F5-6 guard arm · A Tier-A hit on a comment line is not
/// dropped: the comment-line guard skips Tier B only. The
/// PEM rule carries the pin because the merge-marker pattern
/// anchors every alternative at line start, so no
/// comment-prefixed line can be a marker; the guarded path
/// keeps a PEM-downgrade mutant failing here too.
#[test]
fn guarded_comment_line_tier_a_key_persists() {
    let bundle = bundle_with(
        "docs/notes.md",
        vec![(4, "// -----BEGIN RSA PRIVATE KEY-----")],
    );
    let report = run_static(&bundle);
    assert_eq!(report.findings.len(), 1, "findings: {:?}", report.findings);
    let finding = &report.findings[0];
    assert_eq!(
        finding.source_finder, "static:core/private-key-block",
        "Tier-A key rule fires on the comment line"
    );
    assert_eq!(
        finding.severity,
        Severity::Blocking,
        "PEM is never path-guarded"
    );
    assert_eq!(
        finding.proposed_severity, None,
        "no downgrade recorded for PEM"
    );
    assert_eq!(
        finding.gate,
        Some(GateStratum::StaticExempt),
        "finding persists exempt"
    );
    assert!(finding.verifier.is_none(), "static finding has no verifier");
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

/// B4 regression: two credential literals on one line must BOTH
/// be redacted; neither may appear in snippet/title/body.
#[test]
fn two_credentials_one_line_both_redacted() {
    let bundle = bundle_with(
        "src/config.rs",
        vec![(3, r#"let password = "aaaaaaaa1", api_key = "bbbbbbbb2";"#)],
    );
    let report = run_static(&bundle);
    assert!(!report.findings.is_empty(), "credential rule fires");
    for f in &report.findings {
        for ev in &f.evidence {
            assert!(
                !ev.snippet.contains("aaaaaaaa1"),
                "snippet leaks first: {}",
                ev.snippet
            );
            assert!(
                !ev.snippet.contains("bbbbbbbb2"),
                "snippet leaks second: {}",
                ev.snippet
            );
        }
        assert!(!f.title.contains("aaaaaaaa1") && !f.title.contains("bbbbbbbb2"));
        assert!(!f.body.contains("aaaaaaaa1") && !f.body.contains("bbbbbbbb2"));
    }
}

/// m3 regression: multi-byte lines truncate by BYTES so assembled
/// findings pass the v2 validator (snippet budget is bytes).
#[test]
fn multibyte_snippet_respects_byte_budget_and_validates() {
    // A credential hit on a long multibyte line: snippet must
    // stay within the byte budget after redaction.
    let line = format!(r#"let api_key = "canaryvalue1"; // {}"#, "é".repeat(3000));
    let bundle = bundle_with("src/main.rs", vec![(1, line.as_str())]);
    let report = run_static(&bundle);
    for f in &report.findings {
        for ev in &f.evidence {
            assert!(
                ev.snippet.len() <= caduceus::review::MAX_EVIDENCE_SNIPPET_BYTES,
                "snippet {} bytes over budget",
                ev.snippet.len()
            );
            assert!(!ev.snippet.contains("canaryvalue1"), "redacted");
        }
    }
    let doc = caduceus::review::ReviewResult {
        schema_version: caduceus::review::REVIEW_SCHEMA_VERSION,
        status: caduceus::review::ExecutionStatus::Success,
        review: Some(caduceus::review::Review {
            verdict: caduceus::review::derive_verdict(&report.findings),
            summary: "static only".to_string(),
            findings: report.findings,
        }),
        meta: caduceus::review::RunMeta {
            engine_version: "caduceus-engine-3".to_string(),
            finder_model: None,
            verifier_model: None,
            synth_model: None,
            usage: None,
            tool_calls: 0,
            started_at: None,
            finished_at: None,
            migrated_from_schema_version: None,
            rubric_version: None,
            gate_ran: false,
            lane_failures: Vec::new(),
            degraded_reason: None,
            usage_calls_total: 0,
            usage_prompt_n: 0,
            usage_completion_n: 0,
            usage_total_n: 0,
            usd_ceiling_micro: 0,
            usd_pooled_micro: 0,
            usd_upstream_micro: 0,
            usd_computed_micro: 0,
            usd_estimated_micro: 0,
            usd_unavailable_n: 0,
            billed_equiv_tokens: None,
            billed_equiv_incomplete_n: 0,
            counted_face_tokens: None,
            weighted_charged_tokens: None,
            cached_read_tokens: 0,
            cached_read_incomplete_n: 0,
            leg_weight_stage: String::new(),
            finder_usage: None,
            verifier_usage: None,
            synth_usage: None,
            finder_usd_micro: None,
            verifier_usd_micro: None,
            synth_usd_micro: None,
            finder_tool_calls: None,
            verifier_tool_calls: None,
            synth_tool_calls: None,
            gate_mode: None,
            coverage: None,
        },
    };
    caduceus::review::validate_review_result(&doc).expect("assembled doc validates");
}

/// M10: files the line budget never reaches are reported as
/// over-budget, not silently counted as scanned.
#[test]
fn budget_exhaustion_reports_unreached_files() {
    use caduceus::review::engine::prep::ChangedFile;
    let mk = |path: &str, n: u32| ChangedFile {
        path: path.to_string(),
        orig_path: None,
        status: 'M',
        diff: String::new(),
        added_lines: (1..=n)
            .map(|line| AddedLine {
                line,
                text: "let x = 1;".to_string(),
            })
            .collect(),
    };
    let mut bundle = bundle_with("src/a.rs", vec![]);
    bundle.changed_files = vec![
        mk("src/a.rs", 30_000),
        mk("src/b.rs", 30_000),
        mk("src/c.rs", 10),
    ];
    let report = run_static(&bundle);
    assert_eq!(report.files_scanned, 2, "a entered fully, b partially");
    assert_eq!(report.files_over_budget, 1, "c never entered");
}

/// Static half: a line carrying two
/// DIFFERENT credential shapes fires both rules; each finding's
/// snippet must redact BOTH shapes, not only its own rule's.
#[test]
fn cross_rule_line_redacts_both_shapes_in_every_snippet() {
    let bundle = bundle_with(
        "src/config.rs",
        vec![(
            5,
            r#"let password = "hunter2hunter2", let k = "AKIAIOSFODNN7EXAMPLE";"#,
        )],
    );
    let report = run_static(&bundle);
    assert!(
        report.findings.len() >= 2,
        "both credential rules fire: {:?}",
        report
            .findings
            .iter()
            .map(|f| &f.source_finder)
            .collect::<Vec<_>>()
    );
    for f in &report.findings {
        for ev in &f.evidence {
            assert!(
                !ev.snippet.contains("AKIAIOSFODNN7EXAMPLE"),
                "cloud shape leaked via {}: {}",
                f.source_finder,
                ev.snippet
            );
            assert!(
                !ev.snippet.contains("hunter2hunter2"),
                "assignment shape leaked via {}: {}",
                f.source_finder,
                ev.snippet
            );
        }
    }
}

/// Security B1 (non-redact rule): a merge-conflict marker line
/// with a trailing credential must not publish the credential.
#[test]
fn merge_marker_line_with_trailing_credential_redacts_it() {
    let bundle = bundle_with(
        "src/config.rs",
        vec![(2, r#"<<<<<<< HEAD let k = "AKIAIOSFODNN7EXAMPLE""#)],
    );
    let report = run_static(&bundle);
    assert!(!report.findings.is_empty(), "marker rule fires");
    for f in &report.findings {
        for ev in &f.evidence {
            assert!(
                !ev.snippet.contains("AKIAIOSFODNN7EXAMPLE"),
                "credential leaked via marker snippet: {}",
                ev.snippet
            );
        }
    }
}

// ---------------------------------------------------------------------------
// Extended redaction at minting: PEM body + token shapes
// ---------------------------------------------------------------------------

#[test]
fn extended_redactor_strips_pem_body_lines() {
    use caduceus::review::engine::static_analysis::redact_all_credential_patterns;
    let text = "before\n-----BEGIN RSA PRIVATE KEY-----\nMIIEvgIBADANBgSECRETLINE1\nMIIEvgIBADANBgSECRETLINE2\n-----END RSA PRIVATE KEY-----\nafter";
    let out = redact_all_credential_patterns(text);
    assert!(!out.contains("SECRETLINE1"), "body line 1 leaked:\n{out}");
    assert!(!out.contains("SECRETLINE2"), "body line 2 leaked:\n{out}");
    assert!(
        out.contains("before") && out.contains("after"),
        "framing kept:\n{out}"
    );
    // The header shape itself is redacted by the pattern pass.
    assert!(
        !out.contains("BEGIN RSA PRIVATE KEY"),
        "header leaked:\n{out}"
    );
    // Unterminated block redacts to end of text (fail-closed).
    let open = redact_all_credential_patterns("-----BEGIN PRIVATE KEY-----\nTAILSECRET");
    assert!(
        !open.contains("TAILSECRET"),
        "unterminated body leaked:\n{open}"
    );

    // Crit.1: single-line PEM — body and post-END trailing content on the
    // BEGIN line are replaced whole; surrounding framing survives.
    let text =
        "before\n-----BEGIN PRIVATE KEY-----MIISECRETLINE-----END PRIVATE KEY-----trailing\nafter";
    let out = redact_all_credential_patterns(text);
    assert!(
        !out.contains("MIISECRETLINE"),
        "single-line PEM body leaked"
    );
    assert!(!out.contains("trailing"), "post-END trailing leaked");
    assert!(
        out.contains("before") && out.contains("after"),
        "framing kept"
    );

    // Crit.3 ruling condition: escaped-single-line PEM (literal `\n`
    // two-char sequences, ONE real line) is killed by crit.1 truncation —
    // body + END marker + trailing all gone. If this fails, the ruling
    // inverts (see fn-doc record); do not weaken the pin to match.
    let text = "before\n-----BEGIN PRIVATE KEY-----\\nMIISECRETLINE\\n-----END PRIVATE KEY-----trailing\nafter";
    let out = redact_all_credential_patterns(text);
    assert!(!out.contains("MIISECRETLINE"), "escaped body leaked");
    assert!(
        !out.contains("END PRIVATE KEY"),
        "escaped END marker leaked"
    );
    assert!(!out.contains("trailing"), "escaped trailing leaked");
    assert!(
        out.contains("before") && out.contains("after"),
        "framing kept"
    );

    // Crit.1 × unterminated: BEGIN-line remainder redacts, and the block
    // still fails closed to end-of-text (existing pin's shape, extended).
    let text = "before\n-----BEGIN PRIVATE KEY-----TAILSECRET\nnever-closed body";
    let out = redact_all_credential_patterns(text);
    assert!(!out.contains("TAILSECRET"), "unterminated remainder leaked");
    assert!(
        !out.contains("never-closed body"),
        "unterminated tail leaked"
    );
    assert!(out.contains("before"), "framing kept");

    // Multi-line with post-END trailing: END line keeps its marker, drops
    // the trailing remainder; the following real line survives.
    let text = "before\n-----BEGIN PRIVATE KEY-----\nMIISECRETLINE\n-----END PRIVATE KEY-----trailing\nafter";
    let out = redact_all_credential_patterns(text);
    assert!(!out.contains("MIISECRETLINE"), "body leaked");
    assert!(!out.contains("trailing"), "post-END trailing leaked");
    assert!(
        out.contains("before") && out.contains("after"),
        "framing kept"
    );
}

#[test]
fn extended_redactor_strips_token_shapes() {
    use caduceus::review::engine::static_analysis::redact_all_credential_patterns;
    for (shape, secret) in [
        ("ghp_1234567890abcdef", "ghp_1234567890abcdef"),
        ("gho_1234567890abcdef", "gho_1234567890abcdef"),
        ("ghu_1234567890abcdef", "ghu_1234567890abcdef"),
        ("ghs_1234567890abcdef", "ghs_1234567890abcdef"),
        ("ghr_1234567890abcdef", "ghr_1234567890abcdef"),
        (
            "github_pat_11ABCDEFG0aBcDeFgHiJk",
            "github_pat_11ABCDEFG0aBcDeFgHiJk",
        ),
        ("sk-1234567890abcdef", "sk-1234567890abcdef"),
        ("Bearer abcdefgh12345678", "abcdefgh12345678"),
        ("xoxb-1234567890abcd", "xoxb-1234567890abcd"),
        ("xoxp-1234567890abcd", "xoxp-1234567890abcd"),
        (
            "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.dozjgNryP4J3jVmNHl0w5N_XgL0n3AAAA",
            "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.dozjgNryP4J3jVmNHl0w5N_XgL0n3AAAA",
        ),
        ("DB_PASSWORD=hunter2longvalue", "hunter2longvalue"),
    ] {
        let out = redact_all_credential_patterns(&format!("value {shape} end"));
        assert!(!out.contains(secret), "shape {shape} leaked:\n{out}");
    }
    // Short lookalikes are prose, not credentials.
    let out = redact_all_credential_patterns("a sk- short mention and ghp_x");
    assert!(out.contains("sk- short"), "short prose kept:\n{out}");
    // Boundary: 7-char payloads survive, 8-char redact.
    for (kept, gone) in [
        ("sk-1234567", "sk-12345678"),
        ("ghp_1234567", "ghp_12345678"),
        ("Bearer 1234567", "Bearer 12345678"),
    ] {
        let out = redact_all_credential_patterns(&format!("x {kept} y"));
        assert!(out.contains(kept), "7-char {kept} must survive:\n{out}");
        let out = redact_all_credential_patterns(&format!("x {gone} y"));
        assert!(!out.contains(gone), "8-char {gone} must redact:\n{out}");
    }
}

#[test]
fn extended_redactor_unquoted_assignment_guard() {
    use caduceus::review::engine::static_analysis::redact_all_credential_patterns;

    // Positives: env-style, no spaces around `=`. The lowercase rows are
    // ruling condition (i) — without them an uppercase-narrowed pattern
    // would pass every other pin while losing lowercase recall.
    let out = redact_all_credential_patterns("cfg api_key=abcdef1234567890 end");
    assert!(
        !out.contains("abcdef1234567890"),
        "lowercase api_key= leaked"
    );
    let out = redact_all_credential_patterns("cfg db_password=hunter2longvalue end");
    assert!(
        !out.contains("hunter2longvalue"),
        "lowercase db_password= leaked"
    );
    // Quoted but prefixed: assert explicitly. The quoted
    // rule's `\b` misses inside DB_PASSWORD; the unquoted arm's `\S{8,}`
    // swallows the quoted value. Either arm redacting satisfies this pin.
    let out = redact_all_credential_patterns("cfg DB_PASSWORD=\"hunter2long\" end");
    assert!(
        !out.contains("hunter2long"),
        "prefixed quoted DB_PASSWORD leaked"
    );

    // YAML colon and spaced `=` are credential shapes, not prose carve-outs.
    for (leaked, secret) in [
        ("password: correcthorsebattery", "correcthorsebattery"),
        ("secret = recipe-idea-long", "recipe-idea-long"),
        ("password = hunter2longvalue", "hunter2longvalue"),
        (r#""api_key": "abcdef1234567890""#, "abcdef1234567890"),
        (r#""password": "hunter2longvalue""#, "hunter2longvalue"),
        (
            "Authorization: Basic dXNlcjpwYXNzd29yZA==",
            "dXNlcjpwYXNzd29yZA==",
        ),
        (
            "aws_secret_access_key = abcdef1234567890",
            "abcdef1234567890",
        ),
    ] {
        let out = redact_all_credential_patterns(leaked);
        assert!(
            !out.contains(secret),
            "credential shape leaked for {leaked:?}:\n{out}"
        );
    }

    // Floor (ruling condition (iii)): 7-char value unredacted by design —
    // matches the quoted arm's honest 8-char floor. Do not lower it.
    let out = redact_all_credential_patterns("cfg DB_PASSWORD=hunter2 end");
    assert!(
        out.contains("DB_PASSWORD=hunter2"),
        "7-char floor value must survive by design"
    );

    // FP probes (ruling condition (ii)): keyword+`\w*` over-matches here BY
    // ACCEPTED DESIGN — over-redaction in a redactor is fail-closed. The
    // outcome is stated in the PR body; silence is not acceptable.
    let out = redact_all_credential_patterns("cfg secretary=abcdef1234567890 end");
    assert!(
        !out.contains("abcdef1234567890"),
        "secretary= probe outcome changed — restate in PR body"
    );
    let out = redact_all_credential_patterns("cfg passwordless=abcdef1234567890 end");
    assert!(
        !out.contains("abcdef1234567890"),
        "passwordless= probe outcome changed — restate in PR body"
    );
}

#[test]
fn static_snippet_redacts_token_shapes_at_minting() {
    // The extended set applies at finder/static snippet
    // minting, not only verifier assembly. A Tier-A marker line
    // carrying a token shape must publish neither.
    let bundle = bundle_with(
        "src/main.rs",
        vec![(9, "<<<<<<< HEAD ghp_1234567890abcdef sk-1234567890abcdef")],
    );
    let report = run_static(&bundle);
    assert!(
        !report.findings.is_empty(),
        "findings: {:?}",
        report.findings
    );
    for finding in &report.findings {
        let snippet = &finding.evidence[0].snippet;
        assert!(
            !snippet.contains("ghp_1234567890abcdef"),
            "token in snippet:\n{snippet}"
        );
        assert!(
            !snippet.contains("sk-1234567890abcdef"),
            "token in snippet:\n{snippet}"
        );
        assert_eq!(
            finding.gate,
            Some(caduceus::review::GateStratum::StaticExempt)
        );
    }
    let marker = report
        .findings
        .iter()
        .find(|f| f.source_finder == "static:core/merge-conflict-marker")
        .expect("marker finding");
    assert_eq!(marker.finder_confidence, Some(95));
}

/// E1 · Merge-conflict markers in guarded paths (docs
/// component, docs suffix, snapshot component, `.snap`
/// basename, landed test path) downgrade to Warning with
/// Blocking kept as proposed — the row still fires.
#[test]
fn e1_marker_in_guarded_paths_downgrades_to_warning() {
    for path in [
        "docs/guide.md",
        "docs/runbook",
        "notes/readme.markdown",
        "src/__snapshots__/x.rs",
        "src/state.snap",
        "tests/conflict.rs",
    ] {
        let bundle = bundle_with(path, vec![(12, "<<<<<<< HEAD")]);
        let report = run_static(&bundle);
        assert_eq!(report.findings.len(), 1, "guarded marker still fires");
        let finding = &report.findings[0];
        assert_eq!(
            finding.severity,
            Severity::Warning,
            "guarded marker downgrades to warning"
        );
        assert_eq!(
            finding.proposed_severity,
            Some(Severity::Blocking),
            "guard keeps the rule severity as proposed"
        );
        assert_eq!(
            finding.confidence, 95,
            "guard leaves confidence at the rule value"
        );
        assert_eq!(
            finding.gate,
            Some(GateStratum::StaticExempt),
            "guard leaves the stratum untouched"
        );
    }
}

/// E1 negative: the same marker in a plain source path
/// stays Blocking with no proposed severity.
#[test]
fn e1_marker_in_plain_path_stays_blocking() {
    let bundle = bundle_with("src/main.rs", vec![(12, "<<<<<<< HEAD")]);
    let report = run_static(&bundle);
    assert_eq!(report.findings.len(), 1, "marker fires");
    let finding = &report.findings[0];
    assert_eq!(
        finding.severity,
        Severity::Blocking,
        "plain path stays blocking"
    );
    assert_eq!(finding.proposed_severity, None, "no downgrade, no proposed");
}

/// E2 · The PEM rule is never guarded: a private-key header
/// in a guarded path stays Blocking@95 absolute.
#[test]
fn e2_pem_in_guarded_path_stays_blocking() {
    let bundle = bundle_with(
        "docs/guide.md",
        vec![(3, "const KEY: &str = \"-----BEGIN RSA PRIVATE KEY-----\";")],
    );
    let report = run_static(&bundle);
    assert_eq!(report.findings.len(), 1, "pem rule fires");
    let finding = &report.findings[0];
    assert_eq!(
        finding.source_finder, "static:core/private-key-block",
        "pem rule fired"
    );
    assert_eq!(
        finding.severity,
        Severity::Blocking,
        "pem stays blocking under guard"
    );
    assert_eq!(finding.proposed_severity, None, "pem never downgrades");
    assert_eq!(finding.confidence, 95, "pem confidence unchanged");
}

/// CAT · Catalogue completeness: every emitted static rule
/// sits outside the capped category set, over at least four
/// distinct rule ids — a fifth capped-category rule reddens
/// this pin and forces the conversion-bypass revisit.
#[test]
fn cat_static_catalogue_outside_capped_categories() {
    let mut bundle = bundle_with("src/a.rs", vec![(1, "<<<<<<< HEAD")]);
    for (path, line) in [
        (
            "src/b.rs",
            "const KEY: &str = \"-----BEGIN RSA PRIVATE KEY-----\";",
        ),
        ("src/c.rs", "let key = \"AKIAIOSFODNN7EXAMPLE\";"),
        ("src/d.rs", "let api_key = \"sk-live-1234567890\";"),
    ] {
        bundle.changed_files.push(ChangedFile {
            path: path.to_string(),
            orig_path: None,
            status: 'M',
            diff: String::new(),
            added_lines: vec![AddedLine {
                line: 1,
                text: line.to_string(),
            }],
        });
    }
    let report = run_static(&bundle);
    let mut ids: Vec<&str> = report
        .findings
        .iter()
        .map(|f| f.source_finder.as_str())
        .collect();
    ids.sort();
    ids.dedup();
    assert!(
        ids.len() >= 4,
        "catalogue pin observes at least four distinct rules"
    );
    for finding in &report.findings {
        assert!(
            !matches!(
                finding.category,
                Category::Style | Category::Docs | Category::Tests | Category::Other
            ),
            "static catalogue stays outside the capped category set"
        );
    }
}

// ---- residual static-lane pins ----

/// Lane cap: 40 findings across 8 files (5 per file, so no
/// per-rule-per-file drops) truncate to the lane-wide 25 after the
/// deterministic sort; the 15 excess are counted in hits_dropped,
/// never silent. Survivors are the sort-first 25 (all Blocking, so
/// path then line): files f0..f4 complete, f5..f7 dropped whole.
#[test]
fn lane_cap_25_truncates_after_sort_and_counts_drops() {
    // Input order is deliberately reversed (files f7→f0, lines
    // descending) so the survivors below can only be explained
    // by sort-then-truncate: truncate-in-input-order would keep
    // f7..f3 instead and fail every survivor assertion.
    let marker_lines = || {
        (1..=5)
            .rev()
            .map(|n| AddedLine {
                line: n * 10,
                text: "<<<<<<< HEAD".to_string(),
            })
            .collect::<Vec<_>>()
    };
    let mut bundle = bundle_with(
        "src/f7.rs",
        (1..=5).rev().map(|n| (n * 10, "<<<<<<< HEAD")).collect(),
    );
    for i in (0..7).rev() {
        bundle.changed_files.push(ChangedFile {
            path: format!("src/f{i}.rs"),
            orig_path: None,
            status: 'M',
            diff: String::new(),
            added_lines: marker_lines(),
        });
    }
    let report = run_static(&bundle);
    assert_eq!(report.files_scanned, 8);
    assert_eq!(
        report.findings.len(),
        25,
        "lane cap keeps 25 of 40: {:?}",
        report.findings.iter().map(|f| &f.path).collect::<Vec<_>>()
    );
    assert_eq!(report.hits_dropped, 15, "40 minted - 25 kept");
    assert!(
        report
            .findings
            .iter()
            .all(|f| f.path.as_deref().is_some_and(|p| p < "src/f5.rs")),
        "survivors are the sort-first files only: {:?}",
        report.findings.iter().map(|f| &f.path).collect::<Vec<_>>()
    );
    assert_eq!(
        report.findings.last().and_then(|f| f.path.as_deref()),
        Some("src/f4.rs"),
        "25th survivor in path order is f4's last line"
    );
}

/// Scan window: rule matching runs on at most the first
/// 8 KiB of a line. An unanchored credential-assignment hit near
/// the start of a >8 KiB line still fires; the same hit beginning
/// past byte 8192 is outside the window and never seen. (The
/// merge-marker rule is `^`-anchored, so it cannot isolate the
/// window effect — this pin uses the assignment rule.)
#[test]
fn scan_window_8kib_bounds_rule_matching() {
    let in_window = format!(r#"let api_key = "value12345"; {}"#, "x".repeat(9000));
    let past_window = format!(r#"{} password = "value12345""#, "x".repeat(9000));
    let owned: Vec<(u32, String)> = vec![(1, in_window), (2, past_window)];
    let lines: Vec<(u32, &str)> = owned.iter().map(|(n, text)| (*n, text.as_str())).collect();
    let bundle = bundle_with("src/long.rs", lines);
    let report = run_static(&bundle);
    assert_eq!(
        report.findings.len(),
        1,
        "only the in-window hit fires: {:?}",
        report
            .findings
            .iter()
            .map(|f| (f.path.clone(), f.line))
            .collect::<Vec<_>>()
    );
    assert_eq!(report.findings[0].line, Some(1));
    assert_eq!(report.findings[0].evidence[0].line_start, 1);
}

#[test]
fn extended_redactor_strips_new_token_and_url_shapes() {
    use caduceus::review::engine::static_analysis::redact_all_credential_patterns;
    for (shape, secret) in [
        ("glpat-1234567890abcdef", "glpat-1234567890abcdef"),
        (
            "AIzaSyA-1234567890abcdefghijk",
            "AIzaSyA-1234567890abcdefghijk",
        ),
        ("npm_1234567890abcdef", "npm_1234567890abcdef"),
        ("pypi-1234567890abcdef", "pypi-1234567890abcdef"),
        ("hf_1234567890abcdef", "hf_1234567890abcdef"),
        ("ASIAIOSFODNN7EXAMPLE", "ASIAIOSFODNN7EXAMPLE"),
        ("sk_live_1234567890abcd", "sk_live_1234567890abcd"),
        ("rk_live_1234567890abcd", "rk_live_1234567890abcd"),
        ("whsec_1234567890abcd", "whsec_1234567890abcd"),
        ("xapp-1-1234567890abcd", "xapp-1-1234567890abcd"),
        ("xoxe.1234567890-abcdef", "xoxe.1234567890-abcdef"),
        (
            "AGE-SECRET-KEY-1QQQQQQQQQQQQQQQQ",
            "AGE-SECRET-KEY-1QQQQQQQQQQQQQQQQ",
        ),
    ] {
        let out = redact_all_credential_patterns(&format!("value {shape} end"));
        assert!(!out.contains(secret), "shape {shape} leaked:\n{out}");
    }
    let out =
        redact_all_credential_patterns("clone https://user:s3cretpass@github.com/org/repo.git");
    assert!(
        !out.contains("s3cretpass"),
        "URL userinfo password leaked:\n{out}"
    );
}

#[test]
fn high_confidence_prefix_fires_on_comment_lines() {
    let bundle = bundle_with(
        "src/config.rs",
        vec![
            (1, "# AKIAIOSFODNN7EXAMPLE"),
            (2, "// ghp_1234567890abcdef"),
            (3, "# password = \"hunter2hunter2\""),
        ],
    );
    let report = run_static(&bundle);
    let ids: Vec<&str> = report
        .findings
        .iter()
        .map(|f| f.source_finder.as_str())
        .collect();
    assert!(
        ids.contains(&"static:core/cloud-credential"),
        "AKIA comment must fire: {ids:?}"
    );
    assert!(
        ids.contains(&"static:core/high-confidence-token"),
        "ghp_ comment must fire: {ids:?}"
    );
    assert!(
        !ids.contains(&"static:core/credential-assignment"),
        "generic password assignment must keep the comment guard: {ids:?}"
    );
}

/// Snippet window: a hit located past the 2048-byte
/// snippet budget (but inside the 8 KiB scan window) still
/// produces a finding that names its true line in both the
/// finding and the evidence span; only the snippet text is
/// truncated (the snippet is a prefix and need not contain the
/// match).
#[test]
fn hit_past_snippet_window_still_names_its_line() {
    let line = format!(r#"{} password = "value12345""#, "x".repeat(4000));
    let bundle = bundle_with("src/padded.rs", vec![(42, line.as_str())]);
    let report = run_static(&bundle);
    assert_eq!(
        report.findings.len(),
        1,
        "hit at byte ~4000 is inside the scan window: {:?}",
        report.findings
    );
    let finding = &report.findings[0];
    assert_eq!(finding.line, Some(42));
    assert_eq!(finding.evidence[0].line_start, 42);
    assert_eq!(finding.evidence[0].line_end, 42);
    assert!(
        finding.evidence[0].snippet.len() <= caduceus::review::MAX_EVIDENCE_SNIPPET_BYTES,
        "snippet {} bytes over budget",
        finding.evidence[0].snippet.len()
    );
}

// ---- PGP private-key detection ----

/// Static surface: the OpenPGP header variant mints the
/// same Blocking finding as a PEM header, and the snippet
/// redacts the header instead of republishing it.
#[test]
fn pgp_private_key_block_is_blocking_and_header_redacted() {
    let bundle = bundle_with(
        "src/config.rs",
        vec![(
            3,
            "const KEY: &str = \"-----BEGIN PGP PRIVATE KEY BLOCK-----\";",
        )],
    );
    let report = run_static(&bundle);
    assert_eq!(report.findings.len(), 1, "findings: {:?}", report.findings);
    let finding = &report.findings[0];
    assert_eq!(finding.source_finder, "static:core/private-key-block");
    assert_eq!(finding.severity, Severity::Blocking);
    let snippet = &finding.evidence[0].snippet;
    assert!(snippet.contains("«redacted»"), "snippet: {snippet}");
    assert!(
        !snippet.contains("PGP PRIVATE KEY"),
        "snippet leaked key header: {snippet}"
    );
}

/// Redactor surface: OpenPGP block bodies strip exactly
/// like PEM bodies — multi-line, same-line completion,
/// unterminated fail-closed, and the escaped-single-line shape.
#[test]
fn extended_redactor_strips_pgp_block_shapes() {
    use caduceus::review::engine::static_analysis::redact_all_credential_patterns;
    let text = "before\n-----BEGIN PGP PRIVATE KEY BLOCK-----\nPGPSECRETLINE1\nPGPSECRETLINE2\n-----END PGP PRIVATE KEY BLOCK-----\nafter";
    let out = redact_all_credential_patterns(text);
    assert!(
        !out.contains("PGPSECRETLINE1"),
        "body line 1 leaked:\n{out}"
    );
    assert!(
        !out.contains("PGPSECRETLINE2"),
        "body line 2 leaked:\n{out}"
    );
    assert!(
        out.contains("before") && out.contains("after"),
        "framing kept:\n{out}"
    );
    assert!(
        !out.contains("BEGIN PGP PRIVATE KEY BLOCK"),
        "header leaked:\n{out}"
    );

    // Unterminated block redacts to end of text (fail-closed).
    let open = redact_all_credential_patterns("-----BEGIN PGP PRIVATE KEY BLOCK-----\nTAILSECRET");
    assert!(
        !open.contains("TAILSECRET"),
        "unterminated body leaked:\n{open}"
    );

    // Single-line: body and post-END trailing content on the
    // BEGIN line are replaced whole.
    let text =
        "before\n-----BEGIN PGP PRIVATE KEY BLOCK-----PGPSECRETLINE-----END PGP PRIVATE KEY BLOCK-----trailing\nafter";
    let out = redact_all_credential_patterns(text);
    assert!(!out.contains("PGPSECRETLINE"), "single-line body leaked");
    assert!(!out.contains("trailing"), "post-END trailing leaked");
    assert!(
        out.contains("before") && out.contains("after"),
        "framing kept"
    );

    // Escaped single-line (literal `\n` sequences, one real
    // line): same whole-remainder collapse as the PEM pin.
    let text = "before\n-----BEGIN PGP PRIVATE KEY BLOCK-----\\nPGPSECRETLINE\\n-----END PGP PRIVATE KEY BLOCK-----trailing\nafter";
    let out = redact_all_credential_patterns(text);
    assert!(!out.contains("PGPSECRETLINE"), "escaped body leaked");
    assert!(
        !out.contains("END PGP PRIVATE KEY BLOCK"),
        "escaped END marker leaked"
    );
    assert!(!out.contains("trailing"), "escaped trailing leaked");
    assert!(
        out.contains("before") && out.contains("after"),
        "framing kept"
    );
}

#[test]
fn redact_escaped_pem_inside_an_open_block() {
    use caduceus::review::engine::static_analysis::redact_all_credential_patterns;

    let begin = "-----BEGIN RSA PRIVATE KEY-----";
    let end = "-----END RSA PRIVATE KEY-----";
    let text = format!("{begin}\n{begin}\\nBODY\\n{end}\nafter");

    assert_eq!(
        redact_all_credential_patterns(&text),
        format!("«redacted»\n«redacted»{end}\nafter")
    );
}

#[test]
fn redact_pem_with_stray_suffixes_before_markers() {
    use caduceus::review::engine::static_analysis::redact_all_credential_patterns;

    let suffix = "PRIVATE KEY-----";
    let begin = format!("-----BEGIN RSA {suffix}");
    let end = format!("-----END RSA {suffix}");
    let text = format!("{suffix} {begin}FIRSTBODY\nSECONDBODY {suffix} {end}TAIL\nafter");

    assert_eq!(
        redact_all_credential_patterns(&text),
        format!("{suffix} «redacted»«redacted»\n«redacted»{end}«redacted»\nafter")
    );
}

#[test]
fn redact_pem_requires_a_suffix_after_the_prefix() {
    use caduceus::review::engine::static_analysis::redact_all_credential_patterns;

    let stray_begin = "PRIVATE KEY----- -----BEGIN";
    let begin = "-----BEGIN RSA PRIVATE KEY-----";
    let end = "-----END RSA PRIVATE KEY-----";
    let text = format!(
        "{stray_begin}\nbefore\n{begin}\nPRIVATE KEY----- -----END\nSTILLBODY\n{end}\nafter"
    );

    assert_eq!(
        redact_all_credential_patterns(&text),
        format!("{stray_begin}\nbefore\n«redacted»\n«redacted»\n«redacted»\n{end}\nafter")
    );
}

#[test]
fn redact_single_line_pem_before_a_pgp_block() {
    use caduceus::review::engine::static_analysis::redact_all_credential_patterns;

    let begin = "-----BEGIN RSA PRIVATE KEY-----";
    let end = "-----END RSA PRIVATE KEY-----";
    let pgp_begin = "-----BEGIN PGP PRIVATE KEY BLOCK-----";
    let pgp_end = "-----END PGP PRIVATE KEY BLOCK-----";
    let text = format!("é{begin}\\nBODY\\n{end}🦀{pgp_begin}MOREBODY{pgp_end}\nafter");

    assert_eq!(
        redact_all_credential_patterns(&text),
        "é«redacted»«redacted»\nafter"
    );
}

#[test]
fn redact_pem_keeps_block_open_after_same_line_end_then_begin() {
    use caduceus::review::engine::static_analysis::redact_all_credential_patterns;

    let begin = "-----BEGIN RSA PRIVATE KEY-----";
    let end = "-----END RSA PRIVATE KEY-----";
    let cases = [
        (
            format!("{begin}BODYONE{end} {begin}"),
            "«redacted»«redacted»".to_string(),
        ),
        (
            format!("{begin}\n{end} {begin}"),
            format!("«redacted»\n{end}«redacted»"),
        ),
        (
            format!("{begin}BODYONE{end} {begin}BODYTWO{end} {begin}"),
            "«redacted»«redacted»".to_string(),
        ),
    ];

    for (prefix, redacted_prefix) in cases {
        let text = format!("{prefix}\nLEAKCANDIDATE\n{end}\nafter");
        assert_eq!(
            redact_all_credential_patterns(&text),
            format!("{redacted_prefix}\n«redacted»\n{end}\nafter"),
            "case: {prefix}"
        );
    }
}

/// Exact scan-window edges: the
/// 8 KiB window pin previously bracketed the bound only loosely
/// (hit at ~4000 fires, hit at ~9000 does not). A credential
/// assignment whose match ends exactly at byte 8192 fires; the
/// same match ending one byte later does not — its closing
/// quote falls outside the scan text the regex sees.
#[test]
fn scan_window_exact_8192_edges() {
    let suffix = r#" password = "value12345""#;
    assert_eq!(suffix.len(), 24, "edge arithmetic below assumes 24");
    let ends_at_edge = format!("{}{suffix}", "x".repeat(8192 - suffix.len()));
    let endspast_edge = format!("{}{suffix}", "x".repeat(8192 - suffix.len() + 1));
    assert_eq!(ends_at_edge.len(), 8192);
    assert_eq!(endspast_edge.len(), 8193);
    let owned: Vec<(u32, String)> = vec![(1, ends_at_edge), (2, endspast_edge)];
    let lines: Vec<(u32, &str)> = owned.iter().map(|(n, text)| (*n, text.as_str())).collect();
    let bundle = bundle_with("src/edge.rs", lines);
    let report = run_static(&bundle);
    assert_eq!(
        report.findings.len(),
        1,
        "only the match ending exactly at 8192 fires: {:?}",
        report
            .findings
            .iter()
            .map(|f| (f.path.clone(), f.line))
            .collect::<Vec<_>>()
    );
    assert_eq!(report.findings[0].line, Some(1));
    assert_eq!(report.findings[0].evidence[0].line_start, 1);
}

/// Predicate coverage: every allowlisted path shape returns
/// true; production source paths return false.
#[test]
fn is_test_or_fixture_path_predicate_coverage() {
    use caduceus::review::engine::static_analysis::is_test_or_fixture_path;

    // is_test_path shapes (inherited).
    for path in [
        "tests/config_test.rs",
        "test/foo.rs",
        "__tests__/bar.js",
        "src/test_utils.rs",
        "src/foo_test.rs",
        "src/foo_test_bar.rs",
    ] {
        assert!(is_test_or_fixture_path(path), "expected allowlist: {path}");
    }
    // Fixture/mock/spec/example directory components.
    for path in [
        "fixtures/users.yml",
        "Fixtures/User.rs",
        "__fixtures__/data.json",
        "fixture/data.json",
        "testdata/sample.txt",
        "test_data/input.csv",
        "mocks/github.rs",
        "mock/github.rs",
        "__mocks__/fs.js",
        "stubs/server.rs",
        "fakes/clock.rs",
        "spec/helper.rb",
        "specs/integration.rb",
        "example/quickstart.rs",
        "examples/quickstart.rs",
        "src/fixtures/keys.pem",
    ] {
        assert!(is_test_or_fixture_path(path), "expected allowlist: {path}");
    }
    // Laravel/ORM convention: database/factories and database/seeders.
    for path in [
        "database/factories/UserFactory.php",
        "database/seeders/DemoSeeder.php",
    ] {
        assert!(is_test_or_fixture_path(path), "expected allowlist: {path}");
    }
    // Basename patterns.
    for path in [
        "src/auth.spec.ts",
        "src/auth.test.ts",
        "src/auth.fixture.ts",
        "src/auth.mock.ts",
        "src/auth.stub.ts",
        ".env.example",
        "config/settings.example",
        "config.example.yml",
        "fixture_users.rs",
        "src/user_fixture.rs",
        "src/user_fixture.json",
        "user_spec.rb",
    ] {
        assert!(is_test_or_fixture_path(path), "expected allowlist: {path}");
    }
    // Production paths must NOT match — including bare factories/
    // and seeders/ outside a database/ parent, and bare .spec
    // packaging files (RPM/PyInstaller specs are not test files).
    for path in [
        "src/main.rs",
        "src/auth/keys.rs",
        "scripts/deploy.sh",
        "config/prod.yaml",
        "src/review/engine/mod.rs",
        "Cargo.toml",
        "docs/security.md",
        ".env",
        "src/latest/data.rs",
        "src/contest/results.rs",
        "src/factories/user.rs",
        "app/Services/factories/x.rb",
        "src/seeders/defaults.rs",
        "packaging/rpm/caduceus.spec",
    ] {
        assert!(
            !is_test_or_fixture_path(path),
            "production path must not be allowlisted: {path}"
        );
    }
}

/// Seeded real-secret proof: all 4 static secret rules still
/// fire at full severity/confidence on non-test production paths.
#[test]
fn seeded_real_secrets_on_production_paths_fire_at_full_severity() {
    // core/private-key-block: Blocking@95
    let bundle = bundle_with(
        "src/auth/keys.rs",
        vec![(3, "const KEY: &str = \"-----BEGIN RSA PRIVATE KEY-----\";")],
    );
    let report = run_static(&bundle);
    assert_eq!(report.findings.len(), 1, "PEM on src/ fires");
    assert_eq!(report.findings[0].severity, Severity::Blocking);
    assert_eq!(report.findings[0].confidence, 95);
    assert_eq!(
        report.findings[0].source_finder,
        "static:core/private-key-block"
    );
    assert!(report.suppressed_drops.is_empty());

    // core/cloud-credential: Warning@85
    let bundle = bundle_with(
        "scripts/deploy.sh",
        vec![(10, "export AWS_ACCESS_KEY_ID=AKIAIOSFODNN7EXAMPLE")],
    );
    let report = run_static(&bundle);
    assert_eq!(report.findings.len(), 1, "AKIA on scripts/ fires");
    assert_eq!(report.findings[0].severity, Severity::Warning);
    assert_eq!(report.findings[0].confidence, 85);
    assert_eq!(
        report.findings[0].source_finder,
        "static:core/cloud-credential"
    );
    assert!(report.suppressed_drops.is_empty());

    // core/high-confidence-token: Warning@90
    let bundle = bundle_with(
        "config/prod.yaml",
        vec![(7, "github_token: ghp_1234567890abcdef")],
    );
    let report = run_static(&bundle);
    assert_eq!(report.findings.len(), 1, "ghp_ on config/ fires");
    assert_eq!(report.findings[0].severity, Severity::Warning);
    assert_eq!(report.findings[0].confidence, 90);
    assert_eq!(
        report.findings[0].source_finder,
        "static:core/high-confidence-token"
    );
    assert!(report.suppressed_drops.is_empty());

    // core/credential-assignment: Warning@85
    let bundle = bundle_with(
        "src/db/connection.rs",
        vec![(15, "let password = \"hunter2hunter2\";")],
    );
    let report = run_static(&bundle);
    assert_eq!(report.findings.len(), 1, "assignment on src/ fires");
    assert_eq!(report.findings[0].severity, Severity::Warning);
    assert_eq!(report.findings[0].confidence, 85);
    assert_eq!(
        report.findings[0].source_finder,
        "static:core/credential-assignment"
    );
    assert!(report.suppressed_drops.is_empty());
}

/// Allowlist: synthetic secrets across all allowlisted path
/// shapes emit 0 findings and record suppressed drops with
/// full metadata.
#[test]
fn allowlisted_paths_emit_zero_findings_and_record_drops() {
    let cases: Vec<(&str, &str, &str)> = vec![
        // (path, line_text, expected_rule_id)
        (
            "tests/keys_test.rs",
            "const K: &str = \"-----BEGIN RSA PRIVATE KEY-----\";",
            "static:core/private-key-block",
        ),
        (
            "fixtures/aws.yml",
            "access_key: AKIAIOSFODNN7EXAMPLE",
            "static:core/cloud-credential",
        ),
        (
            "testdata/token.txt",
            "token=ghp_1234567890abcdef",
            "static:core/high-confidence-token",
        ),
        (
            "mocks/creds.rs",
            "let password = \"hunter2hunter2\";",
            "static:core/credential-assignment",
        ),
        (
            "src/auth.spec.ts",
            "const key = \"AKIAIOSFODNN7EXAMPLE\";",
            "static:core/cloud-credential",
        ),
        (
            ".env.example",
            "PASSWORD=\"hunter2hunter2\"",
            "static:core/credential-assignment",
        ),
        (
            "database/factories/UserFactory.php",
            "api_key = \"sk-live-1234567890\"",
            "static:core/credential-assignment",
        ),
        (
            "database/seeders/DemoSeeder.php",
            "token: ghp_1234567890abcdef",
            "static:core/high-confidence-token",
        ),
        (
            "examples/quickstart.rs",
            "-----BEGIN PRIVATE KEY-----",
            "static:core/private-key-block",
        ),
        (
            "__mocks__/fs.js",
            "password: \"hunter2hunter2\"",
            "static:core/credential-assignment",
        ),
        (
            "src/user_fixture.json",
            "\"aws_key\": \"AKIAIOSFODNN7EXAMPLE\"",
            "static:core/cloud-credential",
        ),
        (
            "fixture_data.yaml",
            "secret: \"hunter2hunter2\"",
            "static:core/credential-assignment",
        ),
    ];
    for (path, line_text, expected_rule) in &cases {
        let bundle = bundle_with(path, vec![(1, line_text)]);
        let report = run_static(&bundle);
        assert_eq!(
            report.findings.len(),
            0,
            "allowlisted path {path} must emit 0 findings: {:?}",
            report.findings
        );
        assert!(
            !report.suppressed_drops.is_empty(),
            "allowlisted path {path} must record at least one suppressed drop"
        );
        let drop = report
            .suppressed_drops
            .iter()
            .find(|d| d.source_finder.as_deref() == Some(*expected_rule))
            .unwrap_or_else(|| {
                panic!(
                    "expected drop for {expected_rule} on {path}, got: {:?}",
                    report.suppressed_drops
                )
            });
        assert_eq!(drop.reason, "test_fixture_secret_allowlisted");
        assert_eq!(drop.category.as_deref(), Some("security"));
        assert_eq!(drop.path.as_deref(), Some(*path));
        assert_eq!(drop.line, Some(1));
        assert!(drop.confidence.is_some());
        assert!(drop.severity.is_some());
        assert!(!drop.label.is_empty());
    }
}

/// Redaction is unaffected: dummy credentials in allowlisted
/// files are still redacted by redact_all_credential_patterns.
#[test]
fn redaction_still_applies_to_allowlisted_files() {
    use caduceus::review::engine::static_analysis::redact_all_credential_patterns;

    // The redactor is path-agnostic — it operates on text, not
    // paths. Dummy credentials in test files still get redacted
    // in any snippet/diff/log surface that calls it.
    let out = redact_all_credential_patterns("let password = \"hunter2hunter2\";");
    assert!(!out.contains("hunter2hunter2"), "redactor must still fire");
    let out = redact_all_credential_patterns("key = AKIAIOSFODNN7EXAMPLE");
    assert!(
        !out.contains("AKIAIOSFODNN7EXAMPLE"),
        "redactor must still fire"
    );
    let out = redact_all_credential_patterns("token = ghp_1234567890abcdef");
    assert!(
        !out.contains("ghp_1234567890abcdef"),
        "redactor must still fire"
    );
    let out = redact_all_credential_patterns(
        "-----BEGIN RSA PRIVATE KEY-----\nBODY\n-----END RSA PRIVATE KEY-----",
    );
    assert!(!out.contains("BODY"), "PEM body must still redact");
}

/// Starvation proof: an oversized test file packed with dummy
/// secrets does not consume the production finding budget and
/// respects the suppressed-drop cap.
#[test]
fn oversized_test_file_does_not_starve_production_hits() {
    use caduceus::review::engine::static_analysis::{
        MAX_HITS_PER_RULE_PER_FILE, MAX_SUPPRESSED_DROPS,
    };

    let mut bundle = bundle_with("tests/noisy_fixture.rs", vec![]);
    // Adversarial test file FIRST: 500 lines of dummy credentials.
    // Placed before the production file so the scan hits the noisy
    // fixture first — proving isolation regardless of scan order.
    let noisy_lines: Vec<AddedLine> = (1..=500)
        .map(|n| AddedLine {
            line: n,
            text: "let password = \"dummyvalue12345\";".to_string(),
        })
        .collect();
    bundle.changed_files.push(ChangedFile {
        path: "tests/noisy_fixture.rs".to_string(),
        orig_path: None,
        status: 'M',
        diff: String::new(),
        added_lines: noisy_lines,
    });
    // Production file with a real secret — must survive.
    bundle.changed_files.push(ChangedFile {
        path: "src/prod.rs".to_string(),
        orig_path: None,
        status: 'M',
        diff: String::new(),
        added_lines: vec![AddedLine {
            line: 1,
            text: "let password = \"realProductionSecret123\";".to_string(),
        }],
    });

    let report = run_static(&bundle);

    // Production hit survives at full severity.
    let prod = report
        .findings
        .iter()
        .find(|f| f.path.as_deref() == Some("src/prod.rs"))
        .expect("production secret must still fire");
    assert_eq!(prod.severity, Severity::Warning);
    assert_eq!(prod.confidence, 85);

    // No test-file findings leak through.
    assert!(
        report
            .findings
            .iter()
            .all(|f| f.path.as_deref() != Some("tests/noisy_fixture.rs")),
        "no test-file findings may leak: {:?}",
        report.findings
    );

    // Suppressed drops are capped per-rule-per-file and in total.
    let test_drops: Vec<_> = report
        .suppressed_drops
        .iter()
        .filter(|d| d.path.as_deref() == Some("tests/noisy_fixture.rs") && d.count == 1)
        .collect();
    assert!(
        test_drops.len() <= MAX_HITS_PER_RULE_PER_FILE,
        "per-rule-per-file cap respected: {} drops",
        test_drops.len()
    );
    assert!(
        report.suppressed_drops.len() <= MAX_SUPPRESSED_DROPS + 1,
        "total cap + aggregate entry: {} drops",
        report.suppressed_drops.len()
    );

    // The aggregate excess entry accounts for the remainder.
    let total_suppressed: u64 = report.suppressed_drops.iter().map(|d| d.count).sum();
    assert!(
        total_suppressed >= 500,
        "all 500 noisy hits are accounted for: {total_suppressed}"
    );
}

/// Merge-conflict-marker (Category::Correctness) is NOT
/// allowlisted — it still fires on test paths (downgraded to
/// Warning by the guarded-path rule, which is unchanged).
#[test]
fn merge_conflict_marker_still_fires_on_test_paths() {
    let bundle = bundle_with("tests/conflict.rs", vec![(12, "<<<<<<< HEAD")]);
    let report = run_static(&bundle);
    assert_eq!(
        report.findings.len(),
        1,
        "marker rule is Category::Correctness, not allowlisted"
    );
    assert_eq!(
        report.findings[0].source_finder,
        "static:core/merge-conflict-marker"
    );
    // Guarded-path downgrade still applies (is_guarded_marker_path
    // uses is_test_path, which is unchanged).
    assert_eq!(report.findings[0].severity, Severity::Warning);
    assert_eq!(
        report.findings[0].proposed_severity,
        Some(Severity::Blocking)
    );
    assert!(
        report.suppressed_drops.is_empty(),
        "non-security rules are never suppressed"
    );
}
