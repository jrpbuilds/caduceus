//! Sticky v2 renderer tests (Phase 1 §1.7): header invariants
//! shared with v1, table + details shape, byte budget with
//! whole-unit tail-drop, marker/details neutralisation, footer
//! provenance, provisional labelling (B7).

use caduceus::config::PublicationMode;
use caduceus::review::sticky_comment::{
    marker_for_generation, render_sticky_comment_v2, RenderInputV2, STICKY_COMMENT_MAX_BYTES,
};
use caduceus::review::{
    Category, Evidence, FindingV2, ReviewV2, RunMeta, Severity, TokenUsage, Verdict,
};

const SHA: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const OTHER_SHA: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

fn meta() -> RunMeta {
    RunMeta {
        engine_version: "caduceus-engine-1".to_string(),
        finder_model: Some("test-model".to_string()),
        verifier_model: None,
        synth_model: None,
        usage: Some(TokenUsage {
            prompt_tokens: Some(100),
            completion_tokens: Some(50),
            total_tokens: Some(150),
        }),
        tool_calls: 3,
        started_at: None,
        finished_at: None,
        migrated_from_schema_version: None,
    }
}

fn finding(title: &str, severity: Severity) -> FindingV2 {
    FindingV2 {
        id: "f_0123456789abcdef0123456789abcdef".to_string(),
        severity,
        category: Category::Security,
        confidence: 90,
        title: title.to_string(),
        body: "body text".to_string(),
        path: Some("src/main.rs".to_string()),
        line: Some(12),
        line_end: Some(12),
        symbol: None,
        evidence: vec![Evidence {
            path: "src/main.rs".to_string(),
            line_start: 12,
            line_end: 12,
            snippet: "let password = \"hunter2\";".to_string(),
        }],
        repro: None,
        remediation: Some("use env".to_string()),
        source_finder: "core".to_string(),
        verifier: None,
        legacy: false,
    }
}

fn review(findings: Vec<FindingV2>) -> ReviewV2 {
    ReviewV2 {
        verdict: Verdict::Fail,
        summary: "one blocking issue".to_string(),
        findings,
    }
}

fn input<'a>(review: &'a ReviewV2, meta: Option<&'a RunMeta>) -> RenderInputV2<'a> {
    RenderInputV2 {
        review,
        meta,
        reviewed_head_sha: SHA,
        current_head_sha: None,
        review_generation: 1,
        publication_mode: PublicationMode::Update,
    }
}

#[test]
fn render_is_byte_identical_and_keeps_header_invariants() {
    let review = review(vec![finding("hardcoded secret", Severity::Blocking)]);
    let m = meta();
    let input = input(&review, Some(&m));
    let a = render_sticky_comment_v2(&input);
    let b = render_sticky_comment_v2(&input);
    assert_eq!(a, b);

    let marker = marker_for_generation(1);
    assert!(a.starts_with(&marker), "head marker missing: {a}");
    assert!(a.trim_end().ends_with(&marker), "tail marker missing: {a}");
    assert!(a.contains("## Auto review: FAIL"), "heading: {a}");
    assert!(a.contains(&format!("Reviewed SHA: {SHA}")), "sha line: {a}");
    assert!(a.contains("Provisional: no verifier yet"), "B7 label: {a}");
}

#[test]
fn table_row_and_details_block_render_together() {
    let review = review(vec![finding("hardcoded secret", Severity::Blocking)]);
    let m = meta();
    let a = render_sticky_comment_v2(&input(&review, Some(&m)));
    assert!(
        a.contains("| Blocking | src/main.rs:12 | hardcoded secret | security | 90 |"),
        "table row: {a}"
    );
    assert!(
        a.contains("<details><summary>Blocking · hardcoded secret"),
        "details: {a}"
    );
    assert!(a.contains("```\nlet password"), "evidence fence: {a}");
    assert!(a.contains("**Remediation:** use env"), "remediation: {a}");
    assert!(a.contains("</details>"), "details close: {a}");
}

#[test]
fn banner_and_stale_notice_follow_v1_rules() {
    let review = review(vec![]);
    let m = meta();
    let mut inp = input(&review, Some(&m));
    inp.review_generation = 2;
    inp.current_head_sha = Some(OTHER_SHA);
    let a = render_sticky_comment_v2(&inp);
    assert!(a.contains("[!IMPORTANT] Updated for commit"), "banner: {a}");
    assert!(a.contains("Stale revision"), "stale: {a}");

    let mut no_banner = input(&review, Some(&m));
    no_banner.review_generation = 2;
    no_banner.publication_mode = PublicationMode::NewComment;
    let b = render_sticky_comment_v2(&no_banner);
    assert!(
        !b.contains("[!IMPORTANT]"),
        "new_comment suppresses banner: {b}"
    );
}

#[test]
fn footer_shows_engine_model_tokens_and_tool_calls() {
    let review = review(vec![finding("x", Severity::Warning)]);
    let m = meta();
    let a = render_sticky_comment_v2(&input(&review, Some(&m)));
    assert!(a.contains("Engine `caduceus-engine-1`"), "footer: {a}");
    assert!(a.contains("Model `test-model`"), "footer: {a}");
    assert!(a.contains("Tokens: 150"), "footer: {a}");
    assert!(a.contains("Tool calls: 3"), "footer: {a}");

    let b = render_sticky_comment_v2(&input(&review, None));
    assert!(!b.contains("Tool calls:"), "no meta, no footer: {b}");
    // T-m1: meta == None still carries the provisional marker
    // (native rows are gate-off by construction).
    assert!(
        b.contains("Provisional: no verifier yet"),
        "meta-less render is provisional: {b}"
    );
}

#[test]
fn migrated_meta_suppresses_provisional_label() {
    let review = review(vec![]);
    let mut m = meta();
    m.migrated_from_schema_version = Some(1);
    let a = render_sticky_comment_v2(&input(&review, Some(&m)));
    assert!(
        !a.contains("provisional"),
        "migrated rows are not labelled: {a}"
    );
}

#[test]
fn overflow_drops_whole_units_and_stays_under_cap() {
    let mut findings = Vec::new();
    for i in 0..40 {
        let mut f = finding(&format!("finding {i}"), Severity::Warning);
        f.id = format!("f_{i:032}");
        f.body = "x".repeat(4096);
        findings.push(f);
    }
    let review = ReviewV2 {
        verdict: Verdict::Pass,
        summary: "many findings".to_string(),
        findings,
    };
    let m = meta();
    let a = render_sticky_comment_v2(&input(&review, Some(&m)));
    assert!(a.len() <= STICKY_COMMENT_MAX_BYTES, "len {}", a.len());
    assert!(
        a.contains("_Additional findings truncated to fit the comment size limit._"),
        "truncation notice: tail={}",
        &a[a.len().saturating_sub(200)..]
    );
    let marker = marker_for_generation(1);
    // Every surviving table row has its details block.
    let rows = a.matches("| Warning |").count();
    let details = a.matches("<details>").count();
    assert_eq!(rows, details, "rows {rows} vs details {details}");
    assert!(a.trim_end().ends_with(&marker));
}

#[test]
fn hostile_marker_and_details_text_is_neutralised() {
    let mut f = finding("boom", Severity::Blocking);
    f.body = "see <!-- caduceus-auto-review gen=99 --> and </details> injected".to_string();
    f.title = "evil <!-- caduceus-auto-review --> title | pipe".to_string();
    let review = review(vec![f]);
    let m = meta();
    let a = render_sticky_comment_v2(&input(&review, Some(&m)));
    // Only the head and tail markers are real caduceus markers.
    assert_eq!(
        a.matches("<!-- caduceus-auto-review").count(),
        2,
        "render: {a}"
    );
    // The only </details> occurrences are the renderer's own.
    assert_eq!(a.matches("</details>").count(), 1, "render: {a}");
    // Title pipe escaped in the table cell.
    assert!(a.contains("evil <!--"), "title still readable: {a}");
    assert!(a.contains("\\| pipe"), "cell pipe escaped: {a}");
}

#[test]
fn empty_findings_render_no_table() {
    let review = review(vec![]);
    let a = render_sticky_comment_v2(&input(&review, None));
    assert!(!a.contains("| Severity |"), "no table: {a}");
    assert!(
        a.contains("## Auto review: FAIL"),
        "heading still renders: {a}"
    );
}
