//! Canonical sticky renderer tests (v3
//! canonical since the schema v3 bump): header invariants
//! shared with v1, table + details shape, byte budget with
//! whole-unit tail-drop, marker/details neutralisation, footer
//! provenance, provisional labelling (B7).

use caduceus::config::PublicationMode;
use caduceus::review::sticky_comment::{
    marker_for_generation, render_sticky_comment, RenderInput, STICKY_COMMENT_MAX_BYTES,
};
use caduceus::review::{
    parse_review_result_any, Category, Evidence, Finding, GateStratum, Repro, ReproKind, Review,
    RunMeta, Severity, TokenUsage, Verdict,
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
            input_uncached: None,
            cache_read: None,
            cache_write: None,
            output_visible: None,
            reasoning: None,
            reported_charged_micro_usd: None,
            upstream_micro_usd: None,
            is_byok: None,
            legs_complete: false,
            ..Default::default()
        }),
        tool_calls: 3,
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
    }
}

fn finding(title: &str, severity: Severity) -> Finding {
    Finding {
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
        finder_confidence: Some(90),
        proposed_severity: None,
        gate: None,
    }
}

fn review(findings: Vec<Finding>) -> Review {
    Review {
        verdict: Verdict::Fail,
        summary: "one blocking issue".to_string(),
        findings,
    }
}

fn input<'a>(review: &'a Review, meta: Option<&'a RunMeta>) -> RenderInput<'a> {
    RenderInput {
        review,
        meta,
        reviewed_head_sha: SHA,
        current_head_sha: None,
        review_generation: 1,
        publication_mode: PublicationMode::Update,
        repo_full_name: None,
        show_spend: true,
        min_display_confidence: None,
        is_fork: false,
        rerun_command: None,
    }
}

#[test]
fn render_is_byte_identical_and_keeps_header_invariants() {
    let review = review(vec![finding("hardcoded secret", Severity::Blocking)]);
    let m = meta();
    let input = input(&review, Some(&m));
    let a = render_sticky_comment(&input);
    let b = render_sticky_comment(&input);
    assert_eq!(a, b);

    let marker = marker_for_generation(1);
    assert!(a.starts_with(&marker), "head marker missing: {a}");
    assert!(a.trim_end().ends_with(&marker), "tail marker missing: {a}");
    assert!(
        a.contains("## ❌ Auto review: FAIL · provisional: no verifier yet"),
        "heading: {a}"
    );
    assert!(
        a.contains("<sub>Reviewed `aaaaaaaaaaaa` · **1 blocking**</sub>"),
        "subtitle: {a}"
    );
    assert!(a.contains("provisional: no verifier yet"), "B7 label: {a}");
}

#[test]
fn table_row_and_details_block_render_together() {
    let review = review(vec![finding("hardcoded secret", Severity::Blocking)]);
    let m = meta();
    let a = render_sticky_comment(&input(&review, Some(&m)));
    assert!(
        a.contains(
            "<details open>\n<summary>🔴 <strong>Blocking · hardcoded secret</strong> · <code>src/main.rs:12</code></summary>"
        ),
        "card heading: {a}"
    );
    assert!(
        a.contains(
            "```rust\nlet «redacted»\n```\n\n<sub><em>Snippet redacted for safety</em></sub>"
        ),
        "redacted evidence fence: {a}"
    );
    assert!(
        a.contains("> **Remediation:** use env"),
        "remediation callout: {a}"
    );
    assert!(a.contains("</details>"), "details close: {a}");
}

#[test]
fn banner_and_stale_notice_follow_v1_rules() {
    let review = review(vec![]);
    let m = meta();
    let mut inp = input(&review, Some(&m));
    inp.review_generation = 2;
    inp.current_head_sha = Some(OTHER_SHA);
    let a = render_sticky_comment(&inp);
    assert!(
        a.contains("> [!IMPORTANT]\n> Updated for commit"),
        "banner: {a}"
    );
    assert!(a.contains("Stale revision"), "stale: {a}");

    let mut no_banner = input(&review, Some(&m));
    no_banner.review_generation = 2;
    no_banner.publication_mode = PublicationMode::NewComment;
    let b = render_sticky_comment(&no_banner);
    assert!(
        !b.contains("[!IMPORTANT]"),
        "new_comment suppresses banner: {b}"
    );
}

#[test]
fn footer_shows_spend_table_and_provenance_line() {
    let review = review(vec![finding("x", Severity::Warning)]);
    let m = meta();
    let a = render_sticky_comment(&input(&review, Some(&m)));
    assert!(
        a.contains("<summary>Spend & tokens</summary>"),
        "spend drawer: {a}"
    );
    assert!(
        a.contains("| Finder | `test-model` | - | - | - |"),
        "finder row: {a}"
    );
    assert!(
        a.contains("| **Total** | | **150** | **-** | **3** |"),
        "pooled total: {a}"
    );
    assert!(
        a.contains("<sub>`caduceus-engine-1` · 3 tool calls</sub>"),
        "provenance line: {a}"
    );

    let b = render_sticky_comment(&input(&review, None));
    assert!(!b.contains("Spend & tokens"), "no meta, no footer: {b}");
    assert!(!b.contains("tool calls"), "no meta, no provenance: {b}");
    assert!(
        b.contains("provisional: no verifier yet"),
        "meta-less render is provisional: {b}"
    );
}

#[test]
fn migrated_meta_suppresses_provisional_label() {
    let review = review(vec![]);
    let mut m = meta();
    m.migrated_from_schema_version = Some(1);
    let a = render_sticky_comment(&input(&review, Some(&m)));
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
    let review = Review {
        verdict: Verdict::Pass,
        summary: "many findings".to_string(),
        findings,
    };
    let m = meta();
    let a = render_sticky_comment(&input(&review, Some(&m)));
    assert!(a.len() <= STICKY_COMMENT_MAX_BYTES, "len {}", a.len());
    assert!(
        a.contains("_Additional findings truncated to fit the comment size limit._"),
        "truncation notice: tail={}",
        &a[a.len().saturating_sub(200)..]
    );
    let marker = marker_for_generation(1);
    let cards = a
        .matches("<details>\n<summary>🟠 <strong>Warning · ")
        .count();
    assert!(cards > 0 && cards < 40, "cards dropped whole: {cards}");
    assert!(a.trim_end().ends_with(&marker));
}

#[test]
fn hostile_marker_and_details_text_is_neutralised() {
    let mut f = finding("boom", Severity::Blocking);
    f.body = "see <!-- caduceus-auto-review gen=99 --> and </details> injected".to_string();
    f.title = "evil <!-- caduceus-auto-review --> title | pipe".to_string();
    let review = review(vec![f]);
    let m = meta();
    let a = render_sticky_comment(&input(&review, Some(&m)));
    assert_eq!(
        a.matches("<!-- caduceus-auto-review").count(),
        2,
        "render: {a}"
    );
    assert_eq!(
        a.matches("</details>").count(),
        3,
        "only card, evidence, and spend drawer closers:\n{a}"
    );
    assert!(a.contains("evil &lt;!--"), "title marker escaped: {a}");
}

#[test]
fn empty_findings_render_no_table() {
    let review = review(vec![]);
    let a = render_sticky_comment(&input(&review, None));
    assert!(!a.contains("| Severity |"), "no table: {a}");
    assert!(
        a.contains("## ❌ Auto review: FAIL"),
        "heading still renders: {a}"
    );
}

#[test]
fn all_rows_render_contiguously_before_any_details() {
    let review = review(vec![
        finding("first bug", Severity::Blocking),
        finding("second bug", Severity::Warning),
    ]);
    let m = meta();
    let a = render_sticky_comment(&input(&review, Some(&m)));
    let first = a
        .find("<details open>\n<summary>🔴 <strong>Blocking · first bug</strong> · <code>src/main.rs:12</code></summary>")
        .expect("blocking card");
    let second = a
        .find("<details open>\n<summary>🟠 <strong>Warning · second bug</strong> · <code>src/main.rs:12</code></summary>")
        .expect("warning card");
    assert!(first < second, "blocking card precedes warning:\n{a}");
    assert_eq!(a.matches("<details open>\n<summary>").count(), 4);
}

#[test]
fn hostile_evidence_path_and_title_are_neutralised() {
    let mut f = finding("boom </summary> injected", Severity::Blocking);
    f.evidence[0].path = "src/`</details><!-- caduceus-auto-review gen=999 -->`.rs".to_string();
    f.path = Some(f.evidence[0].path.clone());
    let base_review = review(vec![f]);
    let m = meta();
    let a = render_sticky_comment(&input(&base_review, Some(&m)));
    assert_eq!(
        a.matches("<!-- caduceus-auto-review").count(),
        2,
        "exactly head+tail markers:\n{a}"
    );
    assert_eq!(
        a.matches("</details>").count(),
        3,
        "only card, evidence, and spend drawer closers:\n{a}"
    );
    assert!(
        !a.contains("</summary> injected"),
        "summary closer neutralised:\n{a}"
    );
    assert!(
        a.contains("src/'"),
        "backtick in evidence path escaped:\n{a}"
    );
    let mut f2 = finding("x </details > y <details/> z", Severity::Warning);
    f2.body = "a </details > b <summary> c".to_string();
    let review2 = review(vec![f2]);
    let a2 = render_sticky_comment(&input(&review2, Some(&m)));
    assert!(!a2.contains("</details >"), "variant closer broken:\n{a2}");
    assert!(!a2.contains("<details/>"), "variant opener broken:\n{a2}");
    assert!(
        !a2.contains("b <summary> c"),
        "summary opener in body text broken:\n{a2}"
    );
    let mut f3 = finding("plain", Severity::Warning);
    f3.evidence[0].path = "src/AKIAIOSFODNN7EXAMPLE.rs".to_string();
    f3.path = Some(f3.evidence[0].path.clone());
    let review3 = review(vec![f3]);
    let a3 = render_sticky_comment(&input(&review3, Some(&m)));
    assert!(
        !a3.contains("AKIAIOSFODNN7EXAMPLE"),
        "path credential redacted at display:\n{a3}"
    );
}

#[test]
fn hostile_title_and_footer_cells_neutralise_backticks() {
    let mut f = finding("boom `code` injected", Severity::Blocking);
    f.path = Some("src/`weird`.rs".to_string());
    let base_review = review(vec![f]);
    let mut m = meta();
    m.engine_version = "eng```ine".to_string();
    let a = render_sticky_comment(&input(&base_review, Some(&m)));

    assert_eq!(
        a.matches("<!-- caduceus-auto-review").count(),
        2,
        "exactly head+tail markers:\n{a}"
    );
    assert!(!a.contains("`weird`"), "path backtick survived:\n{a}");
    assert!(a.contains("'weird'"), "path backtick neutralised:\n{a}");
    assert!(
        !a.contains("eng```ine"),
        "footer backtick run survived:\n{a}"
    );
    assert!(
        a.contains("<sub>`eng"),
        "provenance delimiters intact:\n{a}"
    );
}

#[test]
fn multibyte_lowercase_shift_neutralises_without_panic() {
    let m = meta();
    let f = finding("\u{212a}</details> tail", Severity::Warning);
    let rev = review(vec![f]);
    let a = render_sticky_comment(&input(&rev, Some(&m)));
    assert!(
        a.contains("\u{212a}&lt;\u{200b}/details&gt; tail"),
        "needle broken and HTML-escaped after multibyte prefix:\n{a}"
    );
    assert!(
        !a.contains("\u{212a}</details>"),
        "raw hostile sequence must not survive:\n{a}"
    );
}

// ---------------------------------------------------------------------------
// Canonical-renderer pins: provisional matrix (T14/T22),
// token footer forms (T15)
// ---------------------------------------------------------------------------

fn gated(f: &mut Finding, gate: GateStratum) {
    f.gate = Some(gate);
}

#[test]
fn t22_provisional_matrix_follows_wa2_predicate() {
    // gate_ran=false (pre-2.1 writers) → provisional.
    let mut m = meta();
    let rev = review(vec![finding("x", Severity::Warning)]);
    let a = render_sticky_comment(&input(&rev, Some(&m)));
    assert!(
        a.contains("provisional: no verifier yet"),
        "gate_ran false:\n{a}"
    );

    // Gate ran, no offending strata → not provisional.
    m.gate_ran = true;
    let a = render_sticky_comment(&input(&rev, Some(&m)));
    assert!(!a.contains("provisional"), "gated run:\n{a}");

    // Gate ran with a GateOff finding → provisional (mixed blob).
    let mut f = finding("x", Severity::Warning);
    gated(&mut f, GateStratum::GateOff);
    let rev = review(vec![f]);
    let a = render_sticky_comment(&input(&rev, Some(&m)));
    assert!(
        a.contains("provisional: no verifier yet"),
        "gate_off row:\n{a}"
    );

    // Mid-batch exhaustion: VerifierError remainder → provisional.
    let mut f = finding("x", Severity::Warning);
    gated(&mut f, GateStratum::VerifierError);
    let rev = review(vec![f]);
    let a = render_sticky_comment(&input(&rev, Some(&m)));
    assert!(
        a.contains("provisional: no verifier yet"),
        "verifier_error row:\n{a}"
    );

    // StaticExempt alone never fires the marker.
    let mut f = finding("x", Severity::Warning);
    gated(&mut f, GateStratum::StaticExempt);
    let rev = review(vec![f]);
    let a = render_sticky_comment(&input(&rev, Some(&m)));
    assert!(!a.contains("provisional"), "static exempt:\n{a}");

    // Empty gated run (R-8b stage-entry): gate_ran=true, no
    // findings → not provisional.
    let rev = review(vec![]);
    let a = render_sticky_comment(&input(&rev, Some(&m)));
    assert!(!a.contains("provisional"), "empty gated run:\n{a}");

    // Migrated-v1 exemption wins over gate_ran=false.
    let mut m = meta();
    m.migrated_from_schema_version = Some(1);
    let rev = review(vec![finding("x", Severity::Warning)]);
    let a = render_sticky_comment(&input(&rev, Some(&m)));
    assert!(!a.contains("provisional"), "migrated v1:\n{a}");
}

#[test]
fn t15_footer_token_forms_follow_wa1_display_rule() {
    let rev = review(vec![finding("x", Severity::Warning)]);

    // Complete reporting + total → bare figure.
    let mut m = meta();
    m.usage_calls_total = 10;
    m.usage_prompt_n = 10;
    m.usage_completion_n = 10;
    m.usage_total_n = 10;
    let a = render_sticky_comment(&input(&rev, Some(&m)));
    assert!(
        a.contains("| **Total** | | **150** |"),
        "complete total:\n{a}"
    );
    assert!(!a.contains("partial sum"), "complete has no caption:\n{a}");

    // Partial + total → caption names the partial sum.
    m.usage_completion_n = 3;
    let a = render_sticky_comment(&input(&rev, Some(&m)));
    assert!(
        a.contains("| **150 (partial sum over reporting calls)** |"),
        "partial total:\n{a}"
    );

    // Parts form, complete → reporting-calls-only caption.
    let mut m = meta();
    m.usage = Some(TokenUsage {
        prompt_tokens: Some(100),
        completion_tokens: Some(50),
        total_tokens: None,
        input_uncached: None,
        cache_read: None,
        cache_write: None,
        output_visible: None,
        reasoning: None,
        reported_charged_micro_usd: None,
        upstream_micro_usd: None,
        is_byok: None,
        legs_complete: false,
        ..Default::default()
    });
    m.usage_calls_total = 10;
    m.usage_prompt_n = 10;
    m.usage_completion_n = 10;
    m.usage_total_n = 10;
    let a = render_sticky_comment(&input(&rev, Some(&m)));
    assert!(
        a.contains("prompt 100, completion 50 (reporting calls only)"),
        "complete parts:\n{a}"
    );

    // Parts form, partial → per-figure (n of m) + caption.
    m.usage_completion_n = 3;
    let a = render_sticky_comment(&input(&rev, Some(&m)));
    assert!(
        a.contains("completion 50 (3 of 10)") && a.contains("(partial sum over reporting calls)"),
        "partial parts:\n{a}"
    );

    // Blind run -> hyphen.
    let mut m = meta();
    m.usage = None;
    m.usage_calls_total = 4;
    let a = render_sticky_comment(&input(&rev, Some(&m)));
    assert!(a.contains("| **Total** | | **-** |"), "blind:\n{a}");

    // Verifier model + degraded reason surface when present.
    let mut m = meta();
    m.verifier_model = Some("verifier-x".to_string());
    m.degraded_reason = Some("loop exhausted".to_string());
    let a = render_sticky_comment(&input(&rev, Some(&m)));
    assert!(
        a.contains("| Verifier | `verifier-x` |"),
        "verifier stamp:\n{a}"
    );
    assert!(
        a.contains("> [!WARNING]\n> **Incomplete review:** loop exhausted"),
        "degraded alert:\n{a}"
    );
}

#[test]
fn t16_footer_usd_column_follows_ceiling_and_spend() {
    let rev = review(vec![finding("x", Severity::Warning)]);

    // No ceiling but judged spend persisted → the Cost USD
    // column shows the pooled figure; the compact judged
    // line renders pooled spend at cents level with
    // no ceiling clause (rung split stays in capture).
    let mut m = meta();
    m.usd_pooled_micro = 1_500_000;
    m.usd_computed_micro = 1_500_000;
    let a = render_sticky_comment(&input(&rev, Some(&m)));
    assert!(a.contains("| Cost USD |"), "usd column:\n{a}");
    assert!(
        a.contains("| **Total** | | **150** | **-** | **3** | **$1.50** |"),
        "pooled usd total:\n{a}"
    );
    assert!(a.contains("**Cost $1.50**"), "computed-only usd line:\n{a}");

    m.usd_ceiling_micro = 2_500_000;
    let a = render_sticky_comment(&input(&rev, Some(&m)));
    assert!(
        a.contains("**Cost $1.50 / $2.50**"),
        "computed-only spend line:\n{a}"
    );

    // Mixed sources → same compact pooled line (the per-rung
    // split is no longer rendered in the footer).
    let mut m = meta();
    m.usd_ceiling_micro = 2_500_000;
    m.usd_pooled_micro = 750_000;
    m.usd_upstream_micro = 500_000;
    m.usd_estimated_micro = 250_000;
    let a = render_sticky_comment(&input(&rev, Some(&m)));
    assert!(
        a.contains("Cost $0.75 / $2.50"),
        "mixed-source spend line:\n{a}"
    );
    assert!(
        !a.contains("upstream $") && !a.contains("estimated $"),
        "rung split not rendered:\n{a}"
    );

    // Ceiling set but nothing judged (all responses missing
    // coverage) → the compact line shows the honest zero.
    let mut m = meta();
    m.usd_ceiling_micro = 2_500_000;
    let a = render_sticky_comment(&input(&rev, Some(&m)));
    assert!(a.contains("Cost $0.00 / $2.50"), "no judged spend:\n{a}");

    // Neither ceiling nor judged spend → tokens-only table, no
    // USD column at all (Mockup A Example 2 shape).
    let m = meta();
    let a = render_sticky_comment(&input(&rev, Some(&m)));
    assert!(!a.contains("Cost USD"), "tokens-only table:\n{a}");
}

// ---------------------------------------------------------------------------
// B1: token/PEM content renders de-identified through v3
// ---------------------------------------------------------------------------

#[test]
fn token_and_pem_content_renders_deidentified() {
    // A v3 blob carrying token shapes in every text field plus a
    // PEM body in the snippet: the canonical v3 renderer must
    // de-identify at display (B1).
    let v3_json = serde_json::json!({
        "schema_version": 3,
        "status": "success",
        "review": {
            "verdict": "pass",
            "summary": "summary ghp_1234567890abcdef here",
            "findings": [{
                "id": "f_0123456789abcdef0123456789abcdef",
                "severity": "warning",
                "category": "security",
                "confidence": 85,
                "title": "leak ghp_1234567890abcdef title",
                "body": "body Bearer abcdefgh12345678 text",
                "path": "src/main.rs",
                "line": 10,
                "line_end": 12,
                "symbol": null,
                "evidence": [{
                    "path": "src/main.rs",
                    "line_start": 10,
                    "line_end": 12,
                    "snippet": "-----BEGIN RSA PRIVATE KEY-----\nABCDEFGHSECRETLINE\n-----END RSA PRIVATE KEY-----"
                }],
                "repro": {"kind": "command", "detail": "run sk-1234567890abcdef now"},
                "remediation": "fix ghp_1234567890abcdef promptly",
                "source_finder": "core",
                "verifier": null,
                "legacy": false
            }]
        },
        "meta": {
            "engine_version": "caduceus-engine-1",
            "finder_model": "finder-x",
            "verifier_model": null,
            "synth_model": null,
            "usage": null,
            "tool_calls": 0,
            "started_at": null,
            "finished_at": null,
            "migrated_from_schema_version": null
        }
    })
    .to_string();
    let canon = parse_review_result_any(&v3_json).expect("v3 parses");
    // Provenance: the blob itself stays verbatim (blob text
    // immutable) — de-identification is a display-boundary act.
    let raw = &canon.review.as_ref().unwrap().findings[0];
    assert!(raw.body.contains("abcdefgh12345678"), "blob stays verbatim");

    let review = canon.review.as_ref().expect("review");
    let rendered = render_sticky_comment(&input(review, Some(&canon.meta)));
    for secret in [
        "ghp_1234567890abcdef",
        "abcdefgh12345678",
        "ABCDEFGHSECRETLINE",
        "sk-1234567890abcdef",
    ] {
        // No secret/rendered interpolation in failure messages:
        // CodeQL cleartext-logging flags panic output carrying
        // the tainted render (alert #11 on this test).
        assert!(!rendered.contains(secret), "secret published");
    }
    assert!(rendered.contains("summary"), "summary still renders");
}

#[test]
fn t15_migrated_counts_zero_footer_is_bare_not_partial() {
    // Discriminating migrated-row pin: usage present with
    // all counts zero (the migration shape) renders the bare
    // legacy figure — never a partial caption.
    let rev = review(vec![finding("x", Severity::Warning)]);
    let m = meta(); // usage Some(150), all counts 0
    assert_eq!(m.usage_calls_total, 0);
    let a = render_sticky_comment(&input(&rev, Some(&m)));
    assert!(
        a.contains("| **Total** | | **150** |"),
        "bare migrated figure:\n{a}"
    );
    assert!(!a.contains("partial sum"), "no partial caption:\n{a}");
    assert!(
        !a.contains("reporting calls only"),
        "no reporting-calls caption:\n{a}"
    );
}

// ---------------------------------------------------------------------------
// Readability pins (grouped figures, bold labels, separators, blob links)
// ---------------------------------------------------------------------------

#[test]
fn grouped_figures_render_in_footer() {
    let rev = review(vec![finding("x", Severity::Warning)]);
    for (total, grouped_total) in [
        (999u64, "999"),
        (1_000, "1,000"),
        (315_737, "315,737"),
        (1_000_000, "1,000,000"),
    ] {
        let mut m = meta();
        m.usage = Some(TokenUsage {
            prompt_tokens: None,
            completion_tokens: None,
            total_tokens: Some(total),
            input_uncached: None,
            cache_read: None,
            cache_write: None,
            output_visible: None,
            reasoning: None,
            reported_charged_micro_usd: None,
            upstream_micro_usd: None,
            is_byok: None,
            legs_complete: false,
            ..Default::default()
        });
        m.tool_calls = 1234;
        let a = render_sticky_comment(&input(&rev, Some(&m)));
        assert!(
            a.contains(&format!("| **Total** | | **{grouped_total}** |")),
            "grouped total figure"
        );
        assert!(a.contains("1,234 tool calls"), "grouped tool-call figure");
    }
}

#[test]
fn token_summary_groups_partial_and_split_forms() {
    let rev = review(vec![finding("x", Severity::Warning)]);
    let mut m = meta();
    m.usage_calls_total = 12_345;
    m.usage_prompt_n = 12_345;
    m.usage_completion_n = 1_234;
    m.usage_total_n = 12_345;
    m.usage = Some(TokenUsage {
        prompt_tokens: Some(100),
        completion_tokens: Some(50),
        total_tokens: Some(1_234_567),
        input_uncached: None,
        cache_read: None,
        cache_write: None,
        output_visible: None,
        reasoning: None,
        reported_charged_micro_usd: None,
        upstream_micro_usd: None,
        is_byok: None,
        legs_complete: false,
        ..Default::default()
    });
    let a = render_sticky_comment(&input(&rev, Some(&m)));
    assert!(
        a.contains("| **1,234,567 (partial sum over reporting calls)** |"),
        "grouped partial total"
    );

    m.usage = Some(TokenUsage {
        prompt_tokens: Some(123_456),
        completion_tokens: Some(50),
        total_tokens: None,
        input_uncached: None,
        cache_read: None,
        cache_write: None,
        output_visible: None,
        reasoning: None,
        reported_charged_micro_usd: None,
        upstream_micro_usd: None,
        is_byok: None,
        legs_complete: false,
        ..Default::default()
    });
    let a = render_sticky_comment(&input(&rev, Some(&m)));
    assert!(
        a.contains("prompt 123,456 (12,345 of 12,345)"),
        "grouped split prompt figure and counts"
    );
    assert!(
        a.contains("completion 50 (1,234 of 12,345)"),
        "grouped split completion counts"
    );
}

#[test]
fn location_cells_link_to_reviewed_sha() {
    let rev = review(vec![finding("linked", Severity::Blocking)]);
    let m = meta();
    let mut inp = input(&rev, Some(&m));
    inp.repo_full_name = Some("jrpbuilds/caduceus");
    let a = render_sticky_comment(&inp);
    assert!(
        a.contains(&format!(
            "<a href=\"https://github.com/jrpbuilds/caduceus/blob/{SHA}/src/main.rs#L12\"><code>src/main.rs:12</code></a>"
        )),
        "metadata location links to the reviewed SHA:\n{a}"
    );
}

#[test]
fn redacted_path_display_matches_link_target() {
    let mut f = finding("redacted", Severity::Warning);
    f.path = Some("fixtures/sk-abcdefgh12345678/key.rs".to_string());
    let rev = review(vec![f]);
    let m = meta();
    let mut inp = input(&rev, Some(&m));
    inp.repo_full_name = Some("jrpbuilds/caduceus");
    let a = render_sticky_comment(&inp);
    assert!(
        !a.contains("sk-abcdefgh12345678"),
        "raw credential-shaped path text never renders"
    );
    assert!(
        a.contains(&format!(
            "<a href=\"https://github.com/jrpbuilds/caduceus/blob/{SHA}/fixtures/%C2%ABredacted%C2%BB/key.rs#L12\"><code>fixtures/«redacted»/key.rs:12</code></a>"
        )),
        "display and href share the full redacted path:\n{a}"
    );
}

#[test]
fn location_link_escapes_backslash_before_brackets() {
    let mut f = finding("escaped", Severity::Warning);
    f.path = Some("src/\\](https://evil.example/x).rs".to_string());
    let rev = review(vec![f]);
    let m = meta();
    let mut inp = input(&rev, Some(&m));
    inp.repo_full_name = Some("jrpbuilds/caduceus");
    let a = render_sticky_comment(&inp);
    assert!(
        a.contains(&format!(
            "<a href=\"https://github.com/jrpbuilds/caduceus/blob/{SHA}/src/"
        )),
        "link destination is the percent-encoded blob URL at the reviewed SHA:\n{a}"
    );
    assert!(
        !a.contains("](https://evil.example"),
        "model link syntax cannot break out:\n{a}"
    );
}

#[test]
fn range_location_links_and_displays_span() {
    let mut f = finding("ranged", Severity::Warning);
    f.line_end = Some(20);
    f.evidence[0].line_end = 15;
    f.evidence[0].snippet = "let x = 1;".to_string();
    let rev = review(vec![f]);
    let m = meta();
    let mut inp = input(&rev, Some(&m));
    inp.repo_full_name = Some("jrpbuilds/caduceus");
    let a = render_sticky_comment(&inp);
    assert!(
        a.contains(&format!(
            "<a href=\"https://github.com/jrpbuilds/caduceus/blob/{SHA}/src/main.rs#L12-L20\"><code>src/main.rs:12-20</code></a>"
        )),
        "range display and anchor in metadata line:\n{a}"
    );
    assert!(
        a.contains(&format!(
            "<summary><code>src/main.rs#L12-L15</code></summary>\n\nhttps://github.com/jrpbuilds/caduceus/blob/{SHA}/src/main.rs#L12-L15\n\n</details>"
        )),
        "evidence card emits bare permalink span:\n{a}"
    );

    let mut single = finding("single", Severity::Warning);
    single.evidence[0].snippet = "let x = 1;".to_string();
    let rev = review(vec![single]);
    let mut inp = input(&rev, Some(&m));
    inp.repo_full_name = Some("jrpbuilds/caduceus");
    let a = render_sticky_comment(&inp);
    assert!(
        a.contains(&format!(
            "<summary><code>src/main.rs#L12</code></summary>\n\nhttps://github.com/jrpbuilds/caduceus/blob/{SHA}/src/main.rs#L12\n\n</details>"
        )),
        "single-line evidence anchor:\n{a}"
    );
    assert!(!a.contains("#L12-L12"), "no collapsed range anchor");
}

#[test]
fn path_without_line_links_without_anchor() {
    let mut f = finding("no line", Severity::Warning);
    f.line = None;
    f.line_end = None;
    let rev = review(vec![f]);
    let m = meta();
    let mut inp = input(&rev, Some(&m));
    inp.repo_full_name = Some("jrpbuilds/caduceus");
    let a = render_sticky_comment(&inp);
    assert!(
        a.contains(&format!(
            "<a href=\"https://github.com/jrpbuilds/caduceus/blob/{SHA}/src/main.rs\"><code>src/main.rs</code></a>"
        )),
        "path-only location links to the blob root:\n{a}"
    );
}

#[test]
fn no_path_omits_location_from_meta_line() {
    let mut f = finding("no path", Severity::Warning);
    f.path = None;
    f.line = None;
    f.line_end = None;
    let rev = review(vec![f]);
    let m = meta();
    let mut inp = input(&rev, Some(&m));
    inp.repo_full_name = Some("jrpbuilds/caduceus");
    let a = render_sticky_comment(&inp);
    assert!(
        a.contains("<sub>Security · High confidence (90%)</sub>"),
        "metadata line omits location without a path:\n{a}"
    );
    assert!(!a.contains("<a href="), "no anchor without a path:\n{a}");

    let rev = review(vec![finding("plain", Severity::Warning)]);
    let a = render_sticky_comment(&input(&rev, Some(&m)));
    assert!(
        !a.contains("github.com/jrpbuilds/caduceus/blob"),
        "no blob links without a slug"
    );
    assert!(
        a.contains("<code>src/main.rs:12</code>"),
        "plain location code without a slug:\n{a}"
    );
}

#[test]
fn blob_url_percent_encodes_path_segments() {
    let m = meta();
    let check = |path: &str, encoded: &str| {
        let mut f = finding("encoded", Severity::Warning);
        f.path = Some(path.to_string());
        f.line = Some(3);
        f.line_end = Some(3);
        let rev = review(vec![f]);
        let mut inp = input(&rev, Some(&m));
        inp.repo_full_name = Some("jrpbuilds/caduceus");
        let a = render_sticky_comment(&inp);
        assert!(
            a.contains(&format!(
                "href=\"https://github.com/jrpbuilds/caduceus/blob/{SHA}/{encoded}#L3\""
            )),
            "path segment percent-encoded:\n{a}"
        );
    };
    check("src/a b#c?d%e.rs", "src/a%20b%23c%3Fd%25e.rs");
    check("src/café.rs", "src/caf%C3%A9.rs");
    check("src/a`b.rs", "src/a%60b.rs");
    check("../etc/passwd", "%2E%2E/etc/passwd");
}

#[test]
fn summary_anchor_and_finding_label_structure() {
    let mut f = finding("hardcoded secret", Severity::Blocking);
    f.evidence[0].snippet = "let x = 1;".to_string();
    f.repro = Some(Repro {
        kind: ReproKind::Scenario,
        detail: "steps to reproduce".to_string(),
    });
    let rev = review(vec![f]);
    let m = meta();
    let mut inp = input(&rev, Some(&m));
    inp.repo_full_name = Some("jrpbuilds/caduceus");
    let a = render_sticky_comment(&inp);
    assert!(
        a.contains("<summary>🔴 <strong>Blocking · hardcoded secret</strong> · <code>src/main.rs:12</code></summary>"),
        "card summary heading:\n{a}"
    );
    assert!(
        a.contains(&format!(
            "<a href=\"https://github.com/jrpbuilds/caduceus/blob/{SHA}/src/main.rs#L12\"><code>src/main.rs:12</code></a>"
        )),
        "HTML anchor location in metadata line:\n{a}"
    );
    assert!(
        a.contains("> **Remediation:** use env"),
        "remediation blockquote:\n{a}"
    );
    assert!(
        a.contains("> **Repro (scenario):** steps to reproduce"),
        "repro blockquote:\n{a}"
    );
    let rem = a.find("> **Remediation:**").unwrap();
    let rep = a.find("> **Repro (scenario):**").unwrap();
    assert!(rem < rep, "remediation precedes repro:\n{a}");
}

#[test]
fn details_blocks_have_no_thematic_break_separators() {
    let rev = review(vec![
        finding("one", Severity::Warning),
        finding("two", Severity::Warning),
        finding("three", Severity::Warning),
    ]);
    let m = meta();
    let a = render_sticky_comment(&input(&rev, Some(&m)));
    assert_eq!(
        a.matches("<details>\n<summary>🟠 <strong>Warning · ")
            .count(),
        3,
        "3+ warnings collapse"
    );
    assert!(
        a.contains("</details>\n\n<details>\n<summary>🟠 <strong>Warning · two</strong> · <code>src/main.rs:12</code></summary>"),
        "no horizontal rule between cards:\n{a}"
    );
}

#[test]
fn footer_is_spend_table_with_provenance_line() {
    let rev = review(vec![finding("x", Severity::Warning)]);
    let m = meta();
    let a = render_sticky_comment(&input(&rev, Some(&m)));
    assert!(
        a.contains("<summary>Spend & tokens</summary>"),
        "spend drawer:\n{a}"
    );
    assert!(
        a.contains(
            "| Stage | Model | Tokens | Cached | Tools |\n| --- | --- | ---: | ---: | ---: |"
        ),
        "right-aligned spend table header:\n{a}"
    );
    let provenance = a
        .lines()
        .find(|line| line.contains("`caduceus-engine-1`"))
        .expect("provenance line present");
    assert!(
        provenance.contains("3 tool calls"),
        "tool calls on the provenance line:\n{a}"
    );
    assert!(
        !provenance.contains("**Tokens:**"),
        "no mega-line footer:\n{a}"
    );
}

#[test]
fn overflow_with_links_stays_under_cap() {
    let mut findings = Vec::new();
    for i in 0..40 {
        let mut f = finding(&format!("finding {i}"), Severity::Warning);
        f.body = "x".repeat(6000);
        findings.push(f);
    }
    let m = meta();
    let rev = review(findings);
    let mut inp = input(&rev, Some(&m));
    inp.repo_full_name = Some("jrpbuilds/caduceus");
    let a = render_sticky_comment(&inp);
    assert!(a.len() <= STICKY_COMMENT_MAX_BYTES, "len stays under cap");
    assert!(
        a.contains("_Additional findings truncated to fit the comment size limit._"),
        "whole units dropped with links enabled"
    );
}

#[test]
fn spend_footer_omits_billed_equivalent_line() {
    // The billed-equivalent essay line is removed from
    // the footer in every shape (figure stamped, unavailable
    // with incomplete count, migrated/plain rows). The
    // figure itself stays in capture/logs — accounting and
    // stamps are unchanged, only the rendering goes.
    let rev = review(Vec::new());
    let mut m = meta();
    m.billed_equiv_tokens = Some(1_234_567);
    m.billed_equiv_incomplete_n = 7;
    m.usage_calls_total = 9;
    let out = render_sticky_comment(&input(&rev, Some(&m)));
    assert!(
        !out.contains("Billed-equivalent"),
        "no billed line with a figure:\n{out}"
    );
    let mut m2 = meta();
    m2.billed_equiv_tokens = None;
    m2.billed_equiv_incomplete_n = 9;
    m2.usage_calls_total = 9;
    let out2 = render_sticky_comment(&input(&rev, Some(&m2)));
    assert!(
        !out2.contains("Billed-equivalent"),
        "no billed line when unavailable:\n{out2}"
    );
    let plain = render_sticky_comment(&input(&rev, Some(&meta())));
    assert!(
        !plain.contains("Billed-equivalent"),
        "no billed line without a figure"
    );
}

fn finding_at(title: &str, severity: Severity, confidence: u8) -> Finding {
    let mut f = finding(title, severity);
    f.confidence = confidence;
    f
}

#[test]
fn below_threshold_findings_collapse_into_one_end_section() {
    let m = meta();
    let review = review(vec![
        finding_at("conf-seventy", Severity::Warning, 70),
        finding_at("conf-sixty-nine", Severity::Warning, 69),
        finding_at("conf-forty", Severity::Warning, 40),
        finding_at("conf-thirty-nine", Severity::Warning, 39),
    ]);
    let mut input40 = input(&review, Some(&m));
    input40.min_display_confidence = Some(40);
    let out40 = render_sticky_comment(&input40);
    let split = out40
        .find("1 finding below 40% confidence (Medium and above) - hidden by display threshold")
        .expect("collapsed heading at 40");
    let (above40, below40) = out40.split_at(split);
    assert!(above40.contains("conf-forty"), "40 stays above");
    assert!(!above40.contains("conf-thirty-nine"), "39 not above");
    assert!(below40.contains("conf-thirty-nine"), "39 inside collapsed");
    assert!(
        below40.contains("Low confidence (39%) - worth double-checking"),
        "exact confidence preserved in expanded detail"
    );
    assert!(
        split > out40.find("conf-forty").unwrap(),
        "collapsed section sits after above-threshold cards"
    );

    let mut input70 = input(&review, Some(&m));
    input70.min_display_confidence = Some(70);
    let out70 = render_sticky_comment(&input70);
    let split70 = out70
        .find("3 findings below 70% confidence (High only) - hidden by display threshold")
        .expect("collapsed heading at 70");
    let (above70, below70) = out70.split_at(split70);
    assert!(above70.contains("conf-seventy"), "70 stays above");
    for title in ["conf-sixty-nine", "conf-forty", "conf-thirty-nine"] {
        assert!(below70.contains(title), "{title} collapsed at 70");
        assert!(!above70.contains(title), "{title} not above at 70");
    }
}

#[test]
fn no_below_threshold_findings_render_identical_to_unset() {
    let m = meta();
    let review = review(vec![
        finding_at("conf-forty", Severity::Warning, 40),
        finding_at("conf-seventy", Severity::Warning, 70),
    ]);
    let mut input40 = input(&review, Some(&m));
    input40.min_display_confidence = Some(40);
    assert_eq!(
        render_sticky_comment(&input40),
        render_sticky_comment(&input(&review, Some(&m))),
        "nothing below threshold => byte-identical output"
    );
}

#[test]
fn all_below_threshold_keeps_collapsed_heading_visible() {
    let m = meta();
    let review = review(vec![
        finding_at("low-one", Severity::Warning, 30),
        finding_at("low-two", Severity::Warning, 20),
    ]);
    let mut input40 = input(&review, Some(&m));
    input40.min_display_confidence = Some(40);
    let out = render_sticky_comment(&input40);
    assert!(
        out.contains("## ❌ Auto review: FAIL"),
        "verdict header still renders: {out}"
    );
    assert!(
        !out.contains("<summary>🔴 <strong>") && !out.contains("<summary>🟠 <strong>"),
        "no above-threshold cards: {out}"
    );
    assert!(
        out.contains(
            "2 findings below 40% confidence (Medium and above) - hidden by display threshold"
        ),
        "collapsed count heading visible (never reads clean): {out}"
    );
    assert!(
        out.contains("Low confidence (30%)") && out.contains("Low confidence (20%)"),
        "exact confidences preserved inside: {out}"
    );
}

#[test]
fn huge_below_threshold_set_stays_within_sticky_cap() {
    let m = meta();
    let mut verbose = finding_at("low-000", Severity::Warning, 30);
    verbose.body = "x".repeat(4_000);
    let mut findings = vec![finding_at("conf-ninety", Severity::Warning, 90)];
    for i in 0..100 {
        let mut f = verbose.clone();
        f.title = format!("low-{i:03}");
        findings.push(f);
    }
    let review = review(findings);
    let mut input40 = input(&review, Some(&m));
    input40.min_display_confidence = Some(40);
    let out = render_sticky_comment(&input40);
    assert!(
        out.len() <= STICKY_COMMENT_MAX_BYTES,
        "render within cap: {} bytes",
        out.len()
    );
    let split = out
        .find("100 findings below 40% confidence (Medium and above) - hidden by display threshold")
        .expect("collapsed heading survives at cap");
    let (above, below) = out.split_at(split);
    assert!(
        above.contains("conf-ninety"),
        "above-threshold finding renders"
    );
    assert!(
        below.contains(
            "additional below-threshold findings omitted to fit the comment size limit._"
        ),
        "omission noted inside the block: {below:.200}"
    );
    assert!(
        below.contains("Low confidence (30%)"),
        "admitted collapsed details carry exact confidence"
    );
}

#[test]
fn above_heavy_render_stays_within_sticky_cap() {
    let m = meta();
    let mut verbose_above = finding_at("above-000", Severity::Warning, 90);
    verbose_above.body = "y".repeat(6_000);
    let mut findings = Vec::new();
    for i in 0..8 {
        let mut f = verbose_above.clone();
        f.id = format!("f-above-{i:03}");
        f.title = format!("above-{i:03}");
        findings.push(f);
    }
    let mut verbose_below = finding_at("low-000", Severity::Warning, 30);
    verbose_below.body = "x".repeat(4_000);
    for i in 0..100 {
        let mut f = verbose_below.clone();
        f.id = format!("f-low-{i:03}");
        f.title = format!("low-{i:03}");
        findings.push(f);
    }
    let review = review(findings);
    let mut input40 = input(&review, Some(&m));
    input40.min_display_confidence = Some(40);
    let out = render_sticky_comment(&input40);
    assert!(
        out.len() <= STICKY_COMMENT_MAX_BYTES,
        "render within cap: {} bytes",
        out.len()
    );
    let split = out
        .find("100 findings below 40% confidence (Medium and above) - hidden by display threshold")
        .expect("collapsed heading survives at cap");
    let (above, below) = out.split_at(split);
    assert!(
        above.contains("above-000"),
        "above-threshold findings render in cards"
    );
    assert!(
        below.contains(
            "additional below-threshold findings omitted to fit the comment size limit._"
        ),
        "omission noted inside the block: {below:.200}"
    );
    assert!(
        below.contains("Low confidence (30%)"),
        "some collapsed details admitted within the charged budget"
    );
}

#[test]
fn below_threshold_details_admit_to_true_budget_boundary() {
    let m = meta();
    let mut big = finding_at("low-big", Severity::Warning, 30);
    big.id = "f-low-big".to_string();
    big.body = "x".repeat(63_900);
    let mut mid = finding_at("low-mid", Severity::Warning, 30);
    mid.id = "f-low-mid".to_string();
    mid.body = "y".repeat(10);
    let mut tail = finding_at("low-tail", Severity::Warning, 30);
    tail.id = "f-low-tail".to_string();
    tail.body = "z".repeat(10);
    let review = review(vec![big, mid, tail]);
    let mut input40 = input(&review, Some(&m));
    input40.min_display_confidence = Some(40);
    let out = render_sticky_comment(&input40);
    assert!(
        out.len() <= STICKY_COMMENT_MAX_BYTES,
        "render within cap: {} bytes",
        out.len()
    );
    for title in ["low-big", "low-mid"] {
        assert!(
            out.contains(title),
            "{title} admitted inside collapsed section (len {}): {out:.200}",
            out.len()
        );
    }
}

// ---------------------------------------------------------------------------
// Golden fixtures. Goldens captured from the base
// (pre-extraction) renderer. Full-meta fixture exercises every spend
// leg: stage models/usages/USD, pooled USD split, ceiling,
// cached stamp, duration provenance.
// ---------------------------------------------------------------------------

fn stage_usage(prompt: u64, completion: u64, total: u64, cache_read: u64) -> TokenUsage {
    TokenUsage {
        prompt_tokens: Some(prompt),
        completion_tokens: Some(completion),
        total_tokens: Some(total),
        cache_read: Some(cache_read),
        ..Default::default()
    }
}

fn full_meta() -> RunMeta {
    let mut m = meta();
    m.verifier_model = Some("verifier-model/2".to_string());
    m.synth_model = Some("synth-model:3".to_string());
    m.finder_usage = Some(stage_usage(1_000, 500, 1_500, 200));
    m.verifier_usage = Some(stage_usage(2_000, 700, 2_700, 300));
    m.synth_usage = Some(stage_usage(3_000, 900, 3_900, 400));
    m.finder_usd_micro = Some(120_000);
    m.verifier_usd_micro = Some(240_000);
    m.synth_usd_micro = Some(360_000);
    m.finder_tool_calls = Some(17);
    m.verifier_tool_calls = Some(0);
    m.synth_tool_calls = Some(0);
    m.usage_calls_total = 3;
    m.usage_prompt_n = 3;
    m.usage_completion_n = 3;
    m.usage_total_n = 3;
    m.usd_ceiling_micro = 1_000_000;
    m.usd_pooled_micro = 720_000;
    m.usd_upstream_micro = 10_000;
    m.usd_computed_micro = 20_000;
    m.usd_estimated_micro = 30_000;
    m.counted_face_tokens = Some(8_100);
    m.cached_read_tokens = 900;
    m.tool_calls = 17;
    let started = chrono::DateTime::<chrono::Utc>::from_timestamp(1_700_000_000, 0)
        .expect("fixture timestamp");
    m.started_at = Some(started);
    m.finished_at = Some(started + chrono::Duration::seconds(125));
    m
}

fn footer_region(body: &str) -> &str {
    let start = body
        .find("<details>\n<summary>Spend & tokens")
        .expect("spend drawer present");
    let end = body
        .rfind(&marker_for_generation(1))
        .expect("tail marker present");
    &body[start..end]
}

const GOLDEN_FULL_ON: &str = r##"<!-- caduceus-auto-review gen=1 -->

## ❌ Auto review: FAIL · provisional: no verifier yet
<sub>Reviewed `aaaaaaaaaaaa` · **1 blocking**</sub>

one blocking issue

---

<details open>
<summary>🔴 <strong>Blocking · hardcoded secret</strong> · <code>src/main.rs:12</code></summary>

body text

<details open>
<summary><code>src/main.rs#L12</code></summary>

```rust
let «redacted»
```

<sub><em>Snippet redacted for safety</em></sub>

</details>

> **Remediation:** use env

<sub>Security · High confidence (90%) · <code>src/main.rs:12</code></sub>

</details>

---

<details>
<summary>Spend & tokens · $0.72 / $1.00</summary>

| Stage | Model | Tokens | Cached | Tools | Cost USD |
| --- | --- | ---: | ---: | ---: | ---: |
| Finder | `test-model` | 1,500 | 200 | 17 | $0.12 |
| Verifier | `verifier-model/2` | 2,700 | 300 | 0 | $0.24 |
| Synth | `synth-model:3` | 3,900 | 400 | 0 | $0.36 |
| **Total** | | **150** | **900** | **17** | **$0.72** |

**Cost $0.72 / $1.00** · Input 100 · Output 50 · Cached 900

</details>

---

<sub>`caduceus-engine-1` · 17 tool calls · 2m 5s</sub>

<!-- caduceus-auto-review gen=1 -->
"##;

const GOLDEN_FULL_OFF: &str = r##"<!-- caduceus-auto-review gen=1 -->

## ❌ Auto review: FAIL · provisional: no verifier yet
<sub>Reviewed `aaaaaaaaaaaa` · **1 blocking**</sub>

one blocking issue

---

<details open>
<summary>🔴 <strong>Blocking · hardcoded secret</strong> · <code>src/main.rs:12</code></summary>

body text

<details open>
<summary><code>src/main.rs#L12</code></summary>

```rust
let «redacted»
```

<sub><em>Snippet redacted for safety</em></sub>

</details>

> **Remediation:** use env

<sub>Security · High confidence (90%) · <code>src/main.rs:12</code></sub>

</details>

---

<sub>`caduceus-engine-1` · 17 tool calls · 2m 5s</sub>

<!-- caduceus-auto-review gen=1 -->
"##;

const FOOTER_FULL: &str = r##"<details>
<summary>Spend & tokens · $0.72 / $1.00</summary>

| Stage | Model | Tokens | Cached | Tools | Cost USD |
| --- | --- | ---: | ---: | ---: | ---: |
| Finder | `test-model` | 1,500 | 200 | 17 | $0.12 |
| Verifier | `verifier-model/2` | 2,700 | 300 | 0 | $0.24 |
| Synth | `synth-model:3` | 3,900 | 400 | 0 | $0.36 |
| **Total** | | **150** | **900** | **17** | **$0.72** |

**Cost $0.72 / $1.00** · Input 100 · Output 50 · Cached 900

</details>

---

<sub>`caduceus-engine-1` · 17 tool calls · 2m 5s</sub>

"##;

const FOOTER_NO_USD: &str = r##"<details>
<summary>Spend & tokens</summary>

| Stage | Model | Tokens | Cached | Tools |
| --- | --- | ---: | ---: | ---: |
| Finder | `test-model` | 1,500 | 200 | 17 |
| Verifier | `verifier-model/2` | 2,700 | 300 | 0 |
| Synth | `synth-model:3` | 3,900 | 400 | 0 |
| **Total** | | **150** | **900** | **17** |

Input 100 · Output 50 · Cached 900

</details>

---

<sub>`caduceus-engine-1` · 17 tool calls · 2m 5s</sub>

"##;

const FOOTER_CEILING_ONLY: &str = r##"<details>
<summary>Spend & tokens · $0.00 / $1.00</summary>

| Stage | Model | Tokens | Cached | Tools | Cost USD |
| --- | --- | ---: | ---: | ---: | ---: |
| Finder | `test-model` | 1,500 | 200 | 17 | - |
| Verifier | `verifier-model/2` | 2,700 | 300 | 0 | - |
| Synth | `synth-model:3` | 3,900 | 400 | 0 | - |
| **Total** | | **150** | **900** | **17** | **$0.00** |

**Cost $0.00 / $1.00** · Input 100 · Output 50 · Cached 900

</details>

---

<sub>`caduceus-engine-1` · 17 tool calls · 2m 5s</sub>

"##;

const FOOTER_POOLED_ONLY: &str = r##"<details>
<summary>Spend & tokens · $0.72</summary>

| Stage | Model | Tokens | Cached | Tools | Cost USD |
| --- | --- | ---: | ---: | ---: | ---: |
| Finder | `test-model` | 1,500 | 200 | 17 | - |
| Verifier | `verifier-model/2` | 2,700 | 300 | 0 | - |
| Synth | `synth-model:3` | 3,900 | 400 | 0 | - |
| **Total** | | **150** | **900** | **17** | **$0.72** |

**Cost $0.72** · Input 100 · Output 50 · Cached 900

</details>

---

<sub>`caduceus-engine-1` · 17 tool calls · 2m 5s</sub>

"##;

const FOOTER_NO_USAGE: &str = r##"<details>
<summary>Spend & tokens · $0.72 / $1.00</summary>

| Stage | Model | Tokens | Cached | Tools | Cost USD |
| --- | --- | ---: | ---: | ---: | ---: |
| Finder | `test-model` | - | - | - | $0.12 |
| Verifier | `verifier-model/2` | - | - | - | $0.24 |
| Synth | `synth-model:3` | - | - | - | $0.36 |
| **Total** | | **-** | **900** | **17** | **$0.72** |

**Cost $0.72 / $1.00** · Cached 900

</details>

---

<sub>`caduceus-engine-1` · 17 tool calls · 2m 5s</sub>

"##;

const FOOTER_MIGRATED: &str = r##"<details>
<summary>Spend & tokens · $0.72 / $1.00</summary>

| Stage | Model | Tokens | Cached | Tools | Cost USD |
| --- | --- | ---: | ---: | ---: | ---: |
| Finder | `test-model` | 1,500 | 200 | - | $0.12 |
| Verifier | `verifier-model/2` | 2,700 | 300 | - | $0.24 |
| Synth | `synth-model:3` | 3,900 | 400 | - | $0.36 |
| **Total** | | **150** | **-** | **17** | **$0.72** |

**Cost $0.72 / $1.00** · Input 100 · Output 50

</details>

---

<sub>`caduceus-engine-1` · 17 tool calls · 2m 5s</sub>

"##;

const FOOTER_INCOMPLETE_CACHE: &str = r##"<details>
<summary>Spend & tokens · $0.72 / $1.00</summary>

| Stage | Model | Tokens | Cached | Tools | Cost USD |
| --- | --- | ---: | ---: | ---: | ---: |
| Finder | `test-model` | 1,500 | ~200 | 17 | $0.12 |
| Verifier | `verifier-model/2` | 2,700 | ~300 | 0 | $0.24 |
| Synth | `synth-model:3` | 3,900 | ~400 | 0 | $0.36 |
| **Total** | | **150** | **~900** | **17** | **$0.72** |

**Cost $0.72 / $1.00** · Input 100 · Output 50 · Cached ~900

</details>

---

<sub>`caduceus-engine-1` · 17 tool calls · 2m 5s</sub>

"##;

#[test]
fn w_f_a1_golden_equality_spend_on() {
    let rev = review(vec![finding("hardcoded secret", Severity::Blocking)]);
    let full = full_meta();
    let body = render_sticky_comment(&input(&rev, Some(&full)));
    assert_eq!(body, GOLDEN_FULL_ON);
    let block = caduceus::review::render_spend_block(&full);
    let inner = block
        .strip_prefix("### 💰 Spend & tokens\n\n")
        .expect("heading prefix");
    assert!(body.contains(inner), "spend table/summary shared verbatim");
}

#[test]
fn w_f_a2_golden_equality_spend_off() {
    let rev = review(vec![finding("hardcoded secret", Severity::Blocking)]);
    let full = full_meta();
    let mut inp = input(&rev, Some(&full));
    inp.show_spend = false;
    let body = render_sticky_comment(&inp);
    assert_eq!(body, GOLDEN_FULL_OFF);
    assert!(
        !body.contains("Spend & tokens"),
        "spend block absent: {body}"
    );
    assert!(
        body.contains("<sub>`caduceus-engine-1` · 17 tool calls · 2m 5s</sub>"),
        "provenance line intact: {body}"
    );
}

fn variant_metas() -> Vec<(RunMeta, &'static str)> {
    let mut no_usd = full_meta();
    no_usd.usd_ceiling_micro = 0;
    no_usd.usd_pooled_micro = 0;
    no_usd.usd_upstream_micro = 0;
    no_usd.usd_computed_micro = 0;
    no_usd.usd_estimated_micro = 0;
    no_usd.finder_usd_micro = None;
    no_usd.verifier_usd_micro = None;
    no_usd.synth_usd_micro = None;
    let mut ceiling_only = full_meta();
    ceiling_only.usd_pooled_micro = 0;
    ceiling_only.usd_upstream_micro = 0;
    ceiling_only.usd_computed_micro = 0;
    ceiling_only.usd_estimated_micro = 0;
    ceiling_only.finder_usd_micro = None;
    ceiling_only.verifier_usd_micro = None;
    ceiling_only.synth_usd_micro = None;
    let mut pooled_only = full_meta();
    pooled_only.usd_ceiling_micro = 0;
    pooled_only.usd_upstream_micro = 0;
    pooled_only.usd_computed_micro = 0;
    pooled_only.usd_estimated_micro = 0;
    pooled_only.finder_usd_micro = None;
    pooled_only.verifier_usd_micro = None;
    pooled_only.synth_usd_micro = None;
    let mut no_usage = full_meta();
    no_usage.usage = None;
    no_usage.finder_usage = None;
    no_usage.verifier_usage = None;
    no_usage.synth_usage = None;
    no_usage.finder_tool_calls = None;
    no_usage.verifier_tool_calls = None;
    no_usage.synth_tool_calls = None;
    let mut migrated = full_meta();
    migrated.counted_face_tokens = None;
    migrated.cached_read_tokens = 0;
    migrated.finder_tool_calls = None;
    migrated.verifier_tool_calls = None;
    migrated.synth_tool_calls = None;
    let mut incomplete = full_meta();
    incomplete.cached_read_incomplete_n = 2;
    vec![
        (full_meta(), FOOTER_FULL),
        (no_usd, FOOTER_NO_USD),
        (ceiling_only, FOOTER_CEILING_ONLY),
        (pooled_only, FOOTER_POOLED_ONLY),
        (no_usage, FOOTER_NO_USAGE),
        (migrated, FOOTER_MIGRATED),
        (incomplete, FOOTER_INCOMPLETE_CACHE),
    ]
}

#[test]
fn w_f_a3_legs_matrix_golden_equality() {
    let rev = review(vec![finding("hardcoded secret", Severity::Blocking)]);
    for (variant, golden) in variant_metas() {
        let body = render_sticky_comment(&input(&rev, Some(&variant)));
        assert_eq!(footer_region(&body), golden);
    }
}

#[test]
fn w_f_a4_truncation_reserve_undisturbed() {
    let mut huge_a = finding("huge-a", Severity::Warning);
    huge_a.body = "x".repeat(40_000);
    let mut huge_b = finding("huge-b", Severity::Warning);
    huge_b.body = "y".repeat(40_000);
    let big_review = review(vec![huge_a, huge_b]);
    let full = full_meta();
    let body = render_sticky_comment(&input(&big_review, Some(&full)));
    assert!(body.len() <= STICKY_COMMENT_MAX_BYTES, "len {}", body.len());
    let tail = format!("{FOOTER_FULL}{}\n", marker_for_generation(1));
    assert!(
        body.ends_with(&tail),
        "footer byte-equal at truncation tail:\n{}",
        &body[body.len().saturating_sub(600)..]
    );
    assert!(body.contains("huge-a"), "first finding survives whole");
    assert!(!body.contains("huge-b"), "tail finding dropped whole");
}

#[test]
fn w_f_a5_extractor_unit_shape() {
    for (variant, golden) in variant_metas() {
        let block = caduceus::review::render_spend_block(&variant);
        assert!(
            block.starts_with("### 💰 Spend & tokens\n\n"),
            "block opens at heading: {block}"
        );
        assert!(block.ends_with('\n'), "block ends with newline: {block}");
        assert!(
            !block.contains("Engine `"),
            "no provenance in spend block: {block}"
        );
        assert!(!block.contains("tool calls"), "no provenance: {block}");
        let inner = block
            .strip_prefix("### 💰 Spend & tokens\n\n")
            .expect("heading prefix");
        assert!(
            golden.contains(inner),
            "extractor table/summary matches drawer body:\n{inner}\n---\n{golden}"
        );
    }
}

#[test]
fn model_text_mentions_links_images_and_html_tags_are_defused() {
    let mut f = finding("Ping @octocat and @org/sec-team", Severity::Warning);
    f.body = concat!(
        "See [phish](https://evil.example/a) and ![px](https://evil.example/p.gif).\n",
        "Ref [link][1]\n[1]: http://evil.example/ref\n",
        "Bare https://evil.example/bare and www.evil.example and mailto:a@b.com.\n",
        "<a href=\"https://evil.example/h\">html</a> <img src=\"https://evil.example/i.png\">\n",
        "Notify @alice and (@bob). Email foo@example.com stays intact."
    )
    .to_string();
    let rev = review(vec![f]);
    let mut inp = input(&rev, None);
    inp.repo_full_name = Some("jrpbuilds/caduceus");
    let rendered = render_sticky_comment(&inp);

    // Raw @ mentions must be defused.
    assert!(
        !rendered.contains("@octocat"),
        "mention leaked:\n{rendered}"
    );
    assert!(
        !rendered.contains("@org/sec-team"),
        "team mention leaked:\n{rendered}"
    );
    assert!(
        !rendered.contains("@alice"),
        "body mention leaked:\n{rendered}"
    );
    assert!(
        !rendered.contains("@bob"),
        "paren mention leaked:\n{rendered}"
    );
    assert!(rendered.contains("@\u{200b}octocat"));
    assert!(rendered.contains("@\u{200b}alice"));
    assert!(
        rendered.contains("foo@example.com"),
        "plain email stays intact"
    );

    // Markdown links, images, ref defs, HTML anchors/imgs, and bare URLs defused.
    assert!(
        !rendered.contains("[phish](https://evil.example"),
        "md link leaked:\n{rendered}"
    );
    assert!(!rendered.contains("![px]("), "md image leaked:\n{rendered}");
    assert!(
        !rendered.contains("[1]: "),
        "ref link def leaked:\n{rendered}"
    );
    assert!(
        !rendered.contains("https://evil.example"),
        "raw https URL leaked:\n{rendered}"
    );
    assert!(
        !rendered.contains("http://evil.example"),
        "raw http URL leaked:\n{rendered}"
    );
    assert!(
        !rendered.contains("www.evil.example"),
        "bare www leaked:\n{rendered}"
    );
    assert!(
        !rendered.contains("<a href=\"https://evil.example"),
        "html anchor leaked:\n{rendered}"
    );
    assert!(
        !rendered.contains("<img src="),
        "html img leaked:\n{rendered}"
    );

    // Daemon-generated GitHub blob links remain live.
    assert!(
        rendered.contains(&format!(
            "https://github.com/jrpbuilds/caduceus/blob/{SHA}/src/main.rs#L12"
        )),
        "daemon-generated blob link must remain intact:\n{rendered}"
    );
}

fn clean_finding(title: &str, severity: Severity, category: Category, confidence: u8) -> Finding {
    let mut f = finding(title, severity);
    f.category = category;
    f.confidence = confidence;
    f.path = Some("src/auth.rs".to_string());
    f.line = Some(42);
    f.line_end = Some(46);
    f.evidence = vec![Evidence {
        path: "src/auth.rs".to_string(),
        line_start: 42,
        line_end: 46,
        snippet: "let token = &header[7..];".to_string(),
    }];
    f
}

#[test]
fn zero_em_dashes_across_all_rendered_states() {
    let mut full = full_meta();
    full.gate_ran = true;
    full.gate_mode = Some("severity_verdict".to_string());
    full.coverage = Some(caduceus::review::CoverageMeta {
        reviewable: 55,
        diffs_seen: 8,
        unseen: 47,
        deep_read_reviewable: 4,
        examined_paths: 6,
        partial_reason: Some("unexamined files remain".to_string()),
        unseen_paths: vec![],
    });

    let fail_rev = Review {
        verdict: Verdict::Fail,
        summary: "Overall summary.\n\n**0 blocking · 1 warning · 1 suggestion** across 3 changed files; 1 skipped.\n\n**Coverage:** 8 of 55 diffs reviewed (4 changed files read via tools, 6 paths read), 47 unseen · **Prep-skipped:** 1 (lockfile 1) · **Lane stops:** none · **Verdict scope:** partial (unexamined files remain)\n\n**Skipped files:**\n- Cargo.lock (lockfile)\n\n**Dropped candidates:** refuted 2 · off_lane_category 1\n\n2 deduped clusters truncated at the dedupe cap.\nToken ceiling reached.".to_string(),
        findings: vec![
            clean_finding("b", Severity::Blocking, Category::Correctness, 95),
            clean_finding("w", Severity::Warning, Category::Performance, 55),
            clean_finding("s", Severity::Suggestion, Category::Style, 35),
        ],
    };
    let clean_pass = Review {
        verdict: Verdict::Pass,
        summary: "**0 blocking · 0 warnings · 0 suggestions** across 4 changed files; 0 skipped."
            .to_string(),
        findings: vec![],
    };
    let mut skip_meta = full.clone();
    skip_meta.coverage = Some(caduceus::review::CoverageMeta {
        reviewable: 0,
        diffs_seen: 0,
        unseen: 0,
        deep_read_reviewable: 0,
        examined_paths: 0,
        partial_reason: None,
        unseen_paths: vec![],
    });
    let mut degraded_meta = full.clone();
    degraded_meta.degraded_reason = Some("incomplete review: loop exhausted".to_string());
    let mut migrated_meta = meta();
    migrated_meta.migrated_from_schema_version = Some(1);
    let mut secret_f = clean_finding("secret", Severity::Blocking, Category::Security, 95);
    secret_f.source_finder = "static:core/private-key-block".to_string();
    let secret_rev = review(vec![secret_f]);
    let mut huge_f = clean_finding("huge", Severity::Warning, Category::Other, 30);
    huge_f.body = "x".repeat(4000);
    let trunc_rev = review(
        (0..30)
            .map(|i| {
                let mut f = huge_f.clone();
                f.id = format!("f_{i:032}");
                f.title = format!("huge-{i}");
                f
            })
            .collect(),
    );

    let cases: Vec<(&str, RenderInput<'_>)> = vec![
        (
            "fail-full",
            RenderInput {
                review: &fail_rev,
                meta: Some(&full),
                reviewed_head_sha: SHA,
                current_head_sha: Some(OTHER_SHA),
                review_generation: 2,
                publication_mode: PublicationMode::Update,
                repo_full_name: Some("owner/repo"),
                is_fork: false,
                show_spend: true,
                min_display_confidence: Some(40),
                rerun_command: Some("/caduceus review"),
            },
        ),
        (
            "clean-pass",
            RenderInput {
                review: &clean_pass,
                meta: Some(&full),
                reviewed_head_sha: SHA,
                current_head_sha: None,
                review_generation: 1,
                publication_mode: PublicationMode::Update,
                repo_full_name: Some("owner/repo"),
                is_fork: false,
                show_spend: false,
                min_display_confidence: None,
                rerun_command: None,
            },
        ),
        (
            "skipped",
            RenderInput {
                review: &clean_pass,
                meta: Some(&skip_meta),
                reviewed_head_sha: SHA,
                current_head_sha: None,
                review_generation: 1,
                publication_mode: PublicationMode::Update,
                repo_full_name: Some("owner/repo"),
                is_fork: false,
                show_spend: false,
                min_display_confidence: None,
                rerun_command: None,
            },
        ),
        (
            "degraded",
            RenderInput {
                review: &fail_rev,
                meta: Some(&degraded_meta),
                reviewed_head_sha: SHA,
                current_head_sha: None,
                review_generation: 1,
                publication_mode: PublicationMode::Update,
                repo_full_name: Some("owner/repo"),
                is_fork: false,
                show_spend: true,
                min_display_confidence: None,
                rerun_command: Some("/caduceus review"),
            },
        ),
        (
            "fork",
            RenderInput {
                review: &fail_rev,
                meta: Some(&full),
                reviewed_head_sha: SHA,
                current_head_sha: None,
                review_generation: 1,
                publication_mode: PublicationMode::Update,
                repo_full_name: Some("owner/repo"),
                is_fork: true,
                show_spend: true,
                min_display_confidence: None,
                rerun_command: None,
            },
        ),
        (
            "secret",
            RenderInput {
                review: &secret_rev,
                meta: Some(&full),
                reviewed_head_sha: SHA,
                current_head_sha: None,
                review_generation: 1,
                publication_mode: PublicationMode::Update,
                repo_full_name: Some("owner/repo"),
                is_fork: false,
                show_spend: true,
                min_display_confidence: None,
                rerun_command: None,
            },
        ),
        (
            "truncated",
            RenderInput {
                review: &trunc_rev,
                meta: Some(&full),
                reviewed_head_sha: SHA,
                current_head_sha: None,
                review_generation: 1,
                publication_mode: PublicationMode::Update,
                repo_full_name: Some("owner/repo"),
                is_fork: false,
                show_spend: true,
                min_display_confidence: Some(40),
                rerun_command: None,
            },
        ),
        (
            "migrated-v1",
            RenderInput {
                review: &clean_pass,
                meta: Some(&migrated_meta),
                reviewed_head_sha: SHA,
                current_head_sha: None,
                review_generation: 1,
                publication_mode: PublicationMode::Update,
                repo_full_name: None,
                is_fork: false,
                show_spend: true,
                min_display_confidence: None,
                rerun_command: None,
            },
        ),
    ];

    for (name, inp) in cases {
        let out = render_sticky_comment(&inp);
        assert!(
            !out.contains('\u{2014}'),
            "em-dash leaked in state {name}:\n{out}"
        );
    }
}

#[test]
fn non_fork_non_redacted_evidence_emits_bare_github_permalink_card() {
    let rev = review(vec![clean_finding(
        "Unchecked slice",
        Severity::Blocking,
        Category::Correctness,
        95,
    )]);
    let m = meta();
    let mut inp = input(&rev, Some(&m));
    inp.repo_full_name = Some("owner/repo");
    inp.is_fork = false;
    let out = render_sticky_comment(&inp);
    let url = format!("https://github.com/owner/repo/blob/{SHA}/src/auth.rs#L42-L46");
    assert!(
        out.contains(&format!(
            "<summary><code>src/auth.rs#L42-L46</code></summary>\n\n{url}\n\n</details>"
        )),
        "bare permalink card:\n{out}"
    );
    assert!(!out.contains("```rust"), "no fenced fallback:\n{out}");
    assert!(!out.contains("Snippet redacted for safety"));
}

#[test]
fn redacted_and_secret_rule_evidence_never_emits_bare_permalink() {
    let mut cases = Vec::new();
    let mut marker = clean_finding("marker", Severity::Warning, Category::Security, 80);
    marker.evidence[0].snippet = "let token = «redacted»;".to_string();
    cases.push(("redacted-marker", marker));

    let mut legacy_tok = clean_finding("legacy-tok", Severity::Warning, Category::Security, 80);
    legacy_tok.evidence[0].snippet = "let tok = \"ghp_1234567890abcdef\";".to_string();
    cases.push(("legacy-token", legacy_tok));

    let mut env_path = clean_finding("env-path", Severity::Warning, Category::Security, 80);
    env_path.path = Some(".env.production".to_string());
    env_path.evidence[0].path = ".env.production".to_string();
    env_path.evidence[0].snippet = "FOO=bar".to_string();
    cases.push(("secret-path", env_path));

    let mut priv_rule = clean_finding("priv-key", Severity::Blocking, Category::Security, 95);
    priv_rule.source_finder = "static:core/private-key-block".to_string();
    priv_rule.evidence[0].snippet = "placeholder".to_string();
    cases.push(("private-key-rule", priv_rule));

    let mut tok_rule = clean_finding("tok-rule", Severity::Warning, Category::Security, 90);
    tok_rule.source_finder = "static:core/high-confidence-token".to_string();
    tok_rule.evidence[0].snippet = "placeholder".to_string();
    cases.push(("high-conf-token-rule", tok_rule));

    let m = meta();
    for (name, f) in cases {
        let rev = review(vec![f]);
        let mut inp = input(&rev, Some(&m));
        inp.repo_full_name = Some("owner/repo");
        inp.is_fork = false;
        let out = render_sticky_comment(&inp);
        assert!(
            !out.contains(&format!("\n\nhttps://github.com/owner/repo/blob/{SHA}/")),
            "bare permalink leaked for {name}:\n{out}"
        );
        assert!(
            out.contains("<sub><em>Snippet redacted for safety</em></sub>"),
            "redaction caption missing for {name}:\n{out}"
        );
    }
}

#[test]
fn fork_pr_evidence_falls_back_to_language_tagged_fence() {
    let rev = review(vec![clean_finding(
        "Unchecked slice",
        Severity::Blocking,
        Category::Correctness,
        95,
    )]);
    let m = meta();
    let mut inp = input(&rev, Some(&m));
    inp.repo_full_name = Some("owner/repo");
    inp.is_fork = true;
    let out = render_sticky_comment(&inp);
    assert!(
        !out.contains("https://github.com/owner/repo/blob/"),
        "fork PR must not emit blob permalink:\n{out}"
    );
    assert!(
        out.contains("```rust\nlet token = &header[7..];\n```"),
        "language-tagged fence:\n{out}"
    );
    assert!(
        !out.contains("Snippet redacted for safety"),
        "fork fallback omits redaction caption:\n{out}"
    );
}

#[test]
fn blocking_and_warning_open_suggestions_grouped_collapsed_with_h4() {
    let rev = review(vec![
        clean_finding("b1", Severity::Blocking, Category::Correctness, 95),
        clean_finding("w1", Severity::Warning, Category::Performance, 65),
        clean_finding("s1", Severity::Suggestion, Category::Style, 80),
        clean_finding("s2", Severity::Suggestion, Category::Docs, 35),
    ]);
    let m = meta();
    let out = render_sticky_comment(&input(&rev, Some(&m)));
    assert!(out.contains("<details open>\n<summary>🔴 <strong>Blocking · b1</strong> · <code>src/auth.rs:42-46</code></summary>"));
    assert!(out.contains("<details open>\n<summary>🟠 <strong>Warning · w1</strong> · <code>src/auth.rs:42-46</code></summary>"));
    assert!(out.contains("<details>\n<summary><strong>🟡 Suggestions (2)</strong></summary>"));
    assert!(out.contains("<h4>s1</h4>"));
    assert!(out.contains("<h4>s2</h4>"));
    assert!(!out.contains("<h3>🟡 Suggestion"));
}

#[test]
fn category_labels_and_warm_banded_confidence_matrix() {
    let categories = [
        (Category::Correctness, "Correctness"),
        (Category::Security, "Security"),
        (Category::Performance, "Performance"),
        (Category::ApiCompat, "API compatibility"),
        (Category::Tests, "Tests"),
        (Category::Docs, "Documentation"),
        (Category::Style, "Style"),
        (Category::Other, "Other"),
    ];
    let confidences = [
        (95, "High confidence (95%)"),
        (70, "High confidence (70%)"),
        (69, "Moderate confidence (69%) - worth a closer look"),
        (40, "Moderate confidence (40%) - worth a closer look"),
        (39, "Low confidence (39%) - worth double-checking"),
        (0, "Low confidence (0%) - worth double-checking"),
    ];
    let m = meta();
    for (cat, label) in categories {
        let rev = review(vec![clean_finding("c", Severity::Warning, cat, 80)]);
        let out = render_sticky_comment(&input(&rev, Some(&m)));
        assert!(
            out.contains(&format!("<sub>{label} ·")),
            "category {label}:\n{out}"
        );
    }
    for (conf, label) in confidences {
        let rev = review(vec![clean_finding(
            "c",
            Severity::Warning,
            Category::Correctness,
            conf,
        )]);
        let out = render_sticky_comment(&input(&rev, Some(&m)));
        assert!(out.contains(label), "confidence {conf} ({label}):\n{out}");
    }
}

#[test]
fn legacy_summary_telemetry_strips_into_review_details_drawer() {
    let clean_rev = Review {
        verdict: Verdict::Pass,
        summary:
            "**0 blocking · 0 warnings · 0 suggestions** across 3 changed files; 2 skipped.\n\n\
**Coverage:** 2 of 3 files examined (2 changed files read via tools, 4 paths read), 1 unseen · \
**Prep-skipped:** 2 (lockfile 1, secret_file 1) · \
**Sampled (priority order):** 1 of 2 priority files unexamined · \
**Lane stops:** none · **Verdict scope:** partial (unexamined files remain)\n\n\
**Skipped files:**\n- Cargo.lock (lockfile)\n- .env.local (secret_file)\n\n\
**Dropped candidates:** refuted 2 · below_drop_band 1 · off_lane_category 3\n\n\
1 deduped cluster truncated at the dedupe cap.\nToken ceiling reached."
                .to_string(),
        findings: vec![],
    };
    let mut m = meta();
    m.gate_ran = true;
    let out = render_sticky_comment(&input(&clean_rev, Some(&m)));
    assert!(out.contains(
        "No blocking issues, warnings, or suggestions found in the reviewed diffs (unexamined files remain)."
    ));
    assert!(out.contains("<summary>Review details & coverage</summary>"));
    assert!(out.contains("| Sampled | 1 of 2 priority files unexamined |"));
    assert!(
        !out.contains("| Stopped early |"),
        "clean stops omitted:\n{out}"
    );
    assert!(
        !out.contains("| Lane stops |"),
        "old lane label gone:\n{out}"
    );
    assert!(out.contains("| Files checked | 2 of 3 files examined (2 changed files read via tools, 4 paths read), 1 unseen |"));
    assert!(out.contains("| Completion | Partial - some changed files were not reached |"));
    assert!(out.contains("| Skipped files | 2 (1 lockfile, 1 secret file) |"));
    assert!(out
        .contains("| Filtered out | 2 dismissed on re-check, 1 low confidence, 3 out of scope |"));
    assert!(!out.contains('\u{2014}'), "no em-dashes:\n{out}");
    assert!(out.contains("| Dedupe cap | 1 deduped cluster truncated at the dedupe cap. |"));
    assert!(out.contains("| Budget ceiling | Token ceiling reached. |"));
    assert!(out.contains("- `Cargo.lock` (lockfile)"));
    assert!(out.contains("- `.env.local` (secret file)"));
    assert!(!out.contains("**Dropped candidates:**"));
}

#[test]
fn drawer_plain_copy_structured_files_checked_and_completion() {
    let summary = "summary text\n\n\
        **Coverage:** 2 of 3 diffs reviewed (2 changed files read via tools, 4 paths read), 1 unseen · \
        **Lane stops:** core/correctness context_window, core/security tokens · \
        **Verdict scope:** partial (unexamined files remain)"
        .to_string();
    let rev = Review {
        verdict: Verdict::Pass,
        summary,
        findings: vec![],
    };
    let mut m = meta();
    m.coverage = Some(caduceus::review::CoverageMeta {
        reviewable: 3,
        diffs_seen: 2,
        unseen: 1,
        deep_read_reviewable: 2,
        examined_paths: 4,
        partial_reason: Some("unexamined files remain".to_string()),
        unseen_paths: vec![],
    });
    let out = render_sticky_comment(&input(&rev, Some(&m)));
    assert!(
        out.contains(
            "| Files checked | 2 of 3 changed files (4 files read in total, 1 not reached) |"
        ),
        "structured files checked:\n{out}"
    );
    assert!(
        out.contains("| Completion | Partial - some changed files were not reached |"),
        "structured completion:\n{out}"
    );
    assert!(
        out.contains("| Stopped early | Correctness (context limit reached), Security (token budget reached) |"),
        "humanized lane stops:\n{out}"
    );
    assert!(!out.contains('\u{2014}'), "no em-dashes:\n{out}");

    let mut complete = meta();
    complete.coverage = Some(caduceus::review::CoverageMeta {
        reviewable: 3,
        diffs_seen: 3,
        unseen: 0,
        deep_read_reviewable: 0,
        examined_paths: 0,
        partial_reason: None,
        unseen_paths: vec![],
    });
    let out = render_sticky_comment(&input(&rev, Some(&complete)));
    assert!(
        out.contains("| Files checked | 3 of 3 changed files |"),
        "complete files checked:\n{out}"
    );
    assert!(
        out.contains("| Completion | Complete - all changed files reviewed |"),
        "complete completion:\n{out}"
    );

    let mut unseen_only = meta();
    unseen_only.coverage = Some(caduceus::review::CoverageMeta {
        reviewable: 5,
        diffs_seen: 3,
        unseen: 2,
        deep_read_reviewable: 0,
        examined_paths: 0,
        partial_reason: Some("token ceiling".to_string()),
        unseen_paths: vec![],
    });
    let out = render_sticky_comment(&input(&rev, Some(&unseen_only)));
    assert!(
        out.contains("| Files checked | 3 of 5 changed files (2 not reached) |"),
        "unseen-only files checked:\n{out}"
    );
    assert!(
        out.contains("| Completion | Partial - review token budget reached |"),
        "token-ceiling completion:\n{out}"
    );

    let mut zero = meta();
    zero.coverage = Some(caduceus::review::CoverageMeta {
        reviewable: 0,
        diffs_seen: 0,
        unseen: 0,
        deep_read_reviewable: 0,
        examined_paths: 0,
        partial_reason: None,
        unseen_paths: vec![],
    });
    let out = render_sticky_comment(&input(&rev, Some(&zero)));
    assert!(
        out.contains("| Files checked | 0 changed files |"),
        "scope-zero files checked:\n{out}"
    );
    assert!(
        out.contains("| Completion | Skipped - no reviewable files changed |"),
        "scope-zero completion:\n{out}"
    );
}

#[test]
fn drawer_plain_copy_filtered_out_and_skipped_counts() {
    let rev = Review {
        verdict: Verdict::Pass,
        summary: "summary text\n\n\
            **Coverage:** 1 of 1 diff reviewed (1 changed file read via tools, 1 path read) · \
            **Prep-skipped:** 2 (lockfile 1, generated 1) · \
            **Lane stops:** none · **Verdict scope:** clean over the examined set\n\n\
            **Dropped candidates:** test_fixture_secret_allowlisted 1 · refuted 2 · \
            dedupe_absorbed 3 · voice_rejected 1 · below_drop_band 2 · off_lane_category 1 · dedupe_cap_100 1"
            .to_string(),
        findings: vec![],
    };
    let mut m = meta();
    m.gate_ran = true;
    let out = render_sticky_comment(&input(&rev, Some(&m)));
    assert!(
        out.contains("| Skipped files | 2 (1 lockfile, 1 generated) |"),
        "count-first skipped files:\n{out}"
    );
    assert!(
        out.contains(
            "| Filtered out | 1 test fixture ignored, 2 dismissed on re-check, 3 duplicates merged, \
             1 filtered by policy, 2 low confidence, 1 out of scope, 1 over finding cap |"
        ),
        "plain filtered-out reasons:\n{out}"
    );
    assert!(
        !out.contains("| Stopped early |"),
        "clean stops omitted:\n{out}"
    );
    assert!(!out.contains('\u{2014}'), "no em-dashes:\n{out}");
}

#[test]
fn drawer_stopped_early_meta_fallback_escapes_hostile_input() {
    let summary = "summary text\n\n\
        **Coverage:** 1 of 1 diff reviewed (1 changed file read via tools, 1 path read) · \
        **Lane stops:** none · **Verdict scope:** clean over the examined set"
        .to_string();
    let rev = Review {
        verdict: Verdict::Pass,
        summary,
        findings: vec![],
    };
    let mut m = meta();
    m.lane_failures = vec![caduceus::review::LaneFailureRecord {
        lane: "core/security".to_string(),
        class: "failed".to_string(),
        message: "boom".to_string(),
    }];
    let out = render_sticky_comment(&input(&rev, Some(&m)));
    assert!(
        out.contains("| Stopped early | Security (check failed) |"),
        "meta failures fill the drawer row:\n{out}"
    );

    let mut hostile = meta();
    hostile.lane_failures = vec![caduceus::review::LaneFailureRecord {
        lane: "core/<details>correctness</details> AKIAIOSFODNN7EXAMPLE".to_string(),
        class: "failed | `tick` https://example.com @someone\nnewline \u{2014} tail".to_string(),
        message: "boom".to_string(),
    }];
    let out = render_sticky_comment(&input(&rev, Some(&hostile)));
    let row = out
        .lines()
        .find(|line| line.contains("| Stopped early |"))
        .expect("stopped-early row present");
    assert!(row.contains("\\|"), "pipe escaped in row:\n{row}");
    assert!(
        !row.contains("`tick`"),
        "backticks neutralised in row:\n{row}"
    );
    assert!(
        !out.contains("AKIAIOSFODNN7EXAMPLE"),
        "credential redacted:\n{out}"
    );
    assert!(
        !row.contains("<details>") && !row.contains("</details>"),
        "hostile HTML tags neutralised in row:\n{row}"
    );
    assert!(
        !out.contains("https://example.com"),
        "URL neutralised:\n{out}"
    );
    assert!(!out.contains("@someone"), "mention neutralised:\n{out}");
    assert!(!out.contains('\u{2014}'), "no em-dashes:\n{out}");
}

#[test]
fn drawer_lane_unavailable_single_token_and_paren_stops() {
    let render_with_stops =
        |lane_stops: &str, failures: Vec<caduceus::review::LaneFailureRecord>| {
            let rev = Review {
                verdict: Verdict::Pass,
                summary: format!(
                    "summary text\n\n\
                 **Coverage:** 1 of 1 diff reviewed (1 changed file read via tools, 1 path read) · \
                 **Lane stops:** {lane_stops} · **Verdict scope:** partial (lane unavailable)"
                ),
                findings: vec![],
            };
            let mut m = meta();
            m.lane_failures = failures;
            render_sticky_comment(&input(&rev, Some(&m)))
        };

    let out = render_with_stops("lane unavailable", vec![]);
    assert!(
        out.contains("| Stopped early | Check unavailable |"),
        "lane unavailable without structured failures:\n{out}"
    );

    let out = render_with_stops(
        "lane unavailable",
        vec![caduceus::review::LaneFailureRecord {
            lane: "core/performance".to_string(),
            class: "failed".to_string(),
            message: "boom".to_string(),
        }],
    );
    assert!(
        out.contains("| Stopped early | Performance (check failed) |"),
        "structured failures win over lane-unavailable text:\n{out}"
    );

    let out = render_with_stops("decode", vec![]);
    assert!(
        out.contains("| Stopped early | malformed model response |"),
        "single-token stop keeps its reason:\n{out}"
    );

    let out = render_with_stops("core/security (tokens)", vec![]);
    assert!(
        out.contains("| Stopped early | Security (token budget reached) |"),
        "parenthesised stop format:\n{out}"
    );
}

#[test]
fn drawer_plural_skipped_filtered_and_hostile_prep_skipped() {
    let rev = Review {
        verdict: Verdict::Pass,
        summary: "summary text\n\n\
            **Coverage:** 1 of 1 diff reviewed (1 changed file read via tools, 1 path read) · \
            **Prep-skipped:** 6 (lockfile 2, secret_file 2, oversized_diff 2) · \
            **Lane stops:** none · **Verdict scope:** clean over the examined set\n\n\
            **Dropped candidates:** test_fixture_secret_allowlisted 2 · dedupe_absorbed 3 · invalid_candidate 2"
            .to_string(),
        findings: vec![],
    };
    let mut m = meta();
    m.gate_ran = true;
    let out = render_sticky_comment(&input(&rev, Some(&m)));
    assert!(
        out.contains("| Skipped files | 6 (2 lockfiles, 2 secret files, 2 oversized diffs) |"),
        "plural skipped files:\n{out}"
    );
    assert!(
        out.contains(
            "| Filtered out | 2 test fixtures ignored, 3 duplicates merged, 2 invalid candidates |"
        ),
        "plural filtered out:\n{out}"
    );

    let hostile = Review {
        verdict: Verdict::Pass,
        summary: "summary text\n\n\
            **Coverage:** 1 of 1 diff reviewed (1 changed file read via tools, 1 path read) · \
            **Prep-skipped:** 3 (lock|file \u{2014} 2, generated 1) · \
            **Lane stops:** none · **Verdict scope:** clean over the examined set"
            .to_string(),
        findings: vec![],
    };
    let out = render_sticky_comment(&input(&hostile, Some(&m)));
    let row = out
        .lines()
        .find(|line| line.contains("| Skipped files |"))
        .expect("skipped-files row present");
    assert!(row.contains("\\|"), "hostile pipe escaped:\n{row}");
    assert!(!row.contains("lock|file"), "raw pipe gone:\n{row}");
    assert!(!out.contains('\u{2014}'), "no em-dashes:\n{out}");

    let fallback = Review {
        verdict: Verdict::Pass,
        summary: "summary text\n\n\
            **Coverage:** 1 of 1 diff reviewed (1 changed file read via tools, 1 path read) · \
            **Prep-skipped:** 2 | injected \u{2014} tail · \
            **Lane stops:** none · **Verdict scope:** clean over the examined set"
            .to_string(),
        findings: vec![],
    };
    let out = render_sticky_comment(&input(&fallback, Some(&m)));
    let row = out
        .lines()
        .find(|line| line.contains("| Skipped files |"))
        .expect("skipped-files row present");
    assert!(row.contains("\\|"), "fallback pipe escaped:\n{row}");
    assert!(!row.contains("2 | injected"), "raw pipe gone:\n{row}");
    assert!(!out.contains('\u{2014}'), "no em-dashes:\n{out}");
}

#[test]
fn drawer_backslash_pipe_parity_never_splits_cells() {
    fn assert_pipes_escaped(value: &str) {
        let mut odd_backslashes = false;
        for ch in value.chars() {
            if ch == '|' {
                assert!(odd_backslashes, "unescaped pipe in cell value:\n{value}");
            }
            odd_backslashes = if ch == '\\' { !odd_backslashes } else { false };
        }
    }
    fn cell_value<'a>(row: &'a str, label: &str) -> &'a str {
        row.strip_prefix(&format!("| {label} | "))
            .and_then(|rest| rest.strip_suffix(" |"))
            .expect("drawer row shape")
    }

    // Even backslash run before the pipe (two literal backslashes):
    // escaping must add one more so the pipe cannot split the cell.
    let summary = "summary text\n\n\
        **Coverage:** 1 of 1 diff reviewed (1 changed file read via tools, 1 path read) · \
        **Lane stops:** none · **Verdict scope:** clean over the examined set"
        .to_string();
    let rev = Review {
        verdict: Verdict::Pass,
        summary,
        findings: vec![],
    };
    let mut m = meta();
    m.lane_failures = vec![caduceus::review::LaneFailureRecord {
        lane: "core/foo\\\\|bar".to_string(),
        class: "failed".to_string(),
        message: "boom".to_string(),
    }];
    let out = render_sticky_comment(&input(&rev, Some(&m)));
    let row = out
        .lines()
        .find(|line| line.contains("| Stopped early |"))
        .expect("stopped-early row present");
    let value = cell_value(row, "Stopped early");
    assert!(
        value.contains("Foo\\\\\\|bar"),
        "even run gains a backslash:\n{value}"
    );
    assert_pipes_escaped(value);

    // Same parity hazard through the parsed Prep-skipped path.
    let hostile = Review {
        verdict: Verdict::Pass,
        summary: "summary text\n\n\
            **Coverage:** 1 of 1 diff reviewed (1 changed file read via tools, 1 path read) · \
            **Prep-skipped:** 1 (foo\\\\|bar 1) · \
            **Lane stops:** none · **Verdict scope:** clean over the examined set"
            .to_string(),
        findings: vec![],
    };
    let mut pm = meta();
    pm.gate_ran = true;
    let out = render_sticky_comment(&input(&hostile, Some(&pm)));
    let row = out
        .lines()
        .find(|line| line.contains("| Skipped files |"))
        .expect("skipped-files row present");
    let value = cell_value(row, "Skipped files");
    assert!(
        value.contains("foo\\\\\\|bar"),
        "even run gains a backslash:\n{value}"
    );
    assert_pipes_escaped(value);
}

#[test]
fn provenance_footer_renders_optional_duration_and_rerun_hint() {
    let rev = review(vec![]);
    let mut m = full_meta();
    m.tool_calls = 1;
    let mut inp = input(&rev, Some(&m));
    inp.show_spend = false;
    inp.rerun_command = Some("/caduceus review");
    let out = render_sticky_comment(&inp);
    assert!(
        out.contains("<sub>`caduceus-engine-1` · 1 tool call · 2m 5s · *Comment `/caduceus review` to re-run*</sub>"),
        "footer with duration and rerun hint:\n{out}"
    );

    let mut bare_m = m.clone();
    bare_m.started_at = None;
    let bare_inp = input(&rev, Some(&bare_m));
    let out_bare = render_sticky_comment(&bare_inp);
    assert!(
        out_bare.contains("<sub>`caduceus-engine-1` · 1 tool call</sub>"),
        "bare footer without duration or rerun hint:\n{out_bare}"
    );
}

#[test]
fn exact_65536_byte_boundary_primary_suggestions_and_below_threshold() {
    let mut findings = Vec::new();
    for i in 0..8 {
        let mut f = clean_finding(
            &format!("p-{i}"),
            Severity::Blocking,
            Category::Correctness,
            95,
        );
        f.id = format!("f_p_{i:028}");
        f.body = "p".repeat(6_000);
        findings.push(f);
    }
    for i in 0..10 {
        let mut f = clean_finding(&format!("s-{i}"), Severity::Suggestion, Category::Style, 80);
        f.id = format!("f_s_{i:028}");
        f.body = "s".repeat(4_000);
        findings.push(f);
    }
    for i in 0..15 {
        let mut f = clean_finding(&format!("l-{i}"), Severity::Warning, Category::Other, 30);
        f.id = format!("f_l_{i:028}");
        f.body = "l".repeat(3_500);
        findings.push(f);
    }
    let rev = review(findings);
    let m = full_meta();
    let mut inp = input(&rev, Some(&m));
    inp.min_display_confidence = Some(40);
    inp.rerun_command = Some("/caduceus review");
    let out = render_sticky_comment(&inp);
    assert!(
        out.len() <= STICKY_COMMENT_MAX_BYTES,
        "overflowed cap: {}",
        out.len()
    );
    assert!(out.contains("_Additional findings truncated to fit the comment size limit._"));
    assert!(
        out.contains("additional below-threshold findings omitted to fit the comment size limit._")
    );
}

#[test]
fn html_heading_divider_and_multiline_blockquote_neutralisation() {
    let mut f = clean_finding(
        "Vec<String> & <h3>spoof</h3>",
        Severity::Blocking,
        Category::Correctness,
        90,
    );
    f.body =
        "<h1>fake</h1> <a>bare</a> <hr/> <blockquote>q</blockquote> <code>c</code> <T> generic"
            .to_string();
    f.remediation = Some("first line\n\n---\n# spoofed heading".to_string());
    f.repro = Some(Repro {
        kind: ReproKind::Command,
        detail: "step 1\n---\nstep 2".to_string(),
    });
    let rev = review(vec![f]);
    let m = meta();
    let out = render_sticky_comment(&input(&rev, Some(&m)));
    assert!(
        out.contains("Vec&lt;String&gt; &amp; &lt;\u{200b}h3&gt;spoof&lt;\u{200b}/h3&gt;"),
        "HTML escaping preserves Rust generics and breaks spoofed headings:\n{out}"
    );
    assert!(!out.contains("<h1>fake</h1>"));
    assert!(!out.contains("<a>bare</a>"));
    assert!(!out.contains("<hr/>"));
    assert!(!out.contains("<blockquote>q</blockquote>"));
    assert!(!out.contains("<code>c</code>"));
    assert!(
        out.contains("<T> generic"),
        "single-letter generic preserved:\n{out}"
    );
    assert!(
        out.contains("> **Remediation:** first line\n>\n> ---\n> # spoofed heading\n\n"),
        "remediation multi-line blockquote stays contained:\n{out}"
    );
    assert!(
        out.contains("> **Repro (command):** step 1\n> ---\n> step 2\n\n"),
        "repro multi-line blockquote stays contained:\n{out}"
    );
}

#[test]
fn oversized_legacy_coverage_line_is_clamped_within_cap() {
    let huge_cov = "a".repeat(60_000);
    let rev = Review {
        verdict: Verdict::Pass,
        summary: format!(
            "**Coverage:** {huge_cov}\n\n\
             **Skipped files:**\n- Cargo.lock (lockfile)\n… (skip list truncated)"
        ),
        findings: vec![],
    };
    let m = meta();
    let out = render_sticky_comment(&input(&rev, Some(&m)));
    assert!(
        out.len() <= STICKY_COMMENT_MAX_BYTES,
        "oversized coverage cell must not overflow cap: {} bytes",
        out.len()
    );
    assert_eq!(
        out.matches("<details>").count() + out.matches("<details open>").count(),
        out.matches("</details>").count(),
        "details tags remain balanced:\n{out}"
    );
    assert!(
        out.contains("- `Cargo.lock` (lockfile)\n- … (skip list truncated)"),
        "skip truncation line renders as its own bullet:\n{out}"
    );
    assert!(
        out.contains("..."),
        "oversized coverage cell indicates truncation"
    );
}

#[test]
fn degraded_and_partial_zero_finding_runs_never_claim_full_clean_pass() {
    let empty_pass = Review {
        verdict: Verdict::Pass,
        summary: "**0 blocking · 0 warnings · 0 suggestions** across 22 changed files; 0 skipped."
            .to_string(),
        findings: vec![],
    };

    // Degraded with 13 of 22 diffs reviewed, 9 unseen.
    let mut degraded_partial = meta();
    degraded_partial.gate_ran = true;
    degraded_partial.degraded_reason = Some("token ceiling reached".to_string());
    degraded_partial.coverage = Some(caduceus::review::CoverageMeta {
        reviewable: 22,
        diffs_seen: 13,
        unseen: 9,
        deep_read_reviewable: 4,
        examined_paths: 6,
        partial_reason: Some("token ceiling".to_string()),
        unseen_paths: vec![],
    });
    let out_dp = render_sticky_comment(&input(&empty_pass, Some(&degraded_partial)));
    assert!(
        out_dp.contains("## ⚠️ Auto review: Incomplete"),
        "degraded heading:\n{out_dp}"
    );
    assert!(
        !out_dp.contains("## ✅ Auto review: PASS"),
        "must not claim PASS:\n{out_dp}"
    );
    assert!(
        out_dp.contains(
            "No blocking issues, warnings, or suggestions found in the 13 reviewed diffs (9 changed files were not examined)."
        ),
        "honest partial prose:\n{out_dp}"
    );
    assert!(
        !out_dp.contains("across the 22 changed files"),
        "must not claim all 22 files clean:\n{out_dp}"
    );

    // Degraded with unseen == 0.
    let mut degraded_full_seen = meta();
    degraded_full_seen.gate_ran = true;
    degraded_full_seen.degraded_reason = Some("wall-clock deadline reached".to_string());
    degraded_full_seen.coverage = Some(caduceus::review::CoverageMeta {
        reviewable: 5,
        diffs_seen: 5,
        unseen: 0,
        deep_read_reviewable: 5,
        examined_paths: 5,
        partial_reason: Some("deadline".to_string()),
        unseen_paths: vec![],
    });
    let out_df = render_sticky_comment(&input(&empty_pass, Some(&degraded_full_seen)));
    assert!(out_df.contains("## ⚠️ Auto review: Incomplete"));
    assert!(out_df.contains(
        "No blocking issues, warnings, or suggestions found before the review reached its limit."
    ));

    // Degraded WITH a blocking finding keeps FAIL.
    let fail_rev = review(vec![clean_finding(
        "real bug",
        Severity::Blocking,
        Category::Correctness,
        90,
    )]);
    let out_fail = render_sticky_comment(&input(&fail_rev, Some(&degraded_partial)));
    assert!(
        out_fail.contains("## ❌ Auto review: FAIL"),
        "blocking wins over degraded:\n{out_fail}"
    );

    // Non-degraded partial with 1 unseen file uses singular "was".
    let mut partial_one = meta();
    partial_one.gate_ran = true;
    partial_one.coverage = Some(caduceus::review::CoverageMeta {
        reviewable: 4,
        diffs_seen: 3,
        unseen: 1,
        deep_read_reviewable: 2,
        examined_paths: 2,
        partial_reason: Some("unexamined files remain".to_string()),
        unseen_paths: vec![],
    });
    let out_p1 = render_sticky_comment(&input(&empty_pass, Some(&partial_one)));
    assert!(
        out_p1.contains("## ⚠️ Auto review: PASS (partial coverage)"),
        "partial coverage heading:\n{out_p1}"
    );
    assert!(
        out_p1.contains(
            "No blocking issues, warnings, or suggestions found in the 3 reviewed diffs (1 changed file was not examined)."
        ),
        "singular unseen prose:\n{out_p1}"
    );

    // Clean complete pass keeps PASS and full-count prose.
    let mut clean_complete = meta();
    clean_complete.gate_ran = true;
    clean_complete.coverage = Some(caduceus::review::CoverageMeta {
        reviewable: 4,
        diffs_seen: 4,
        unseen: 0,
        deep_read_reviewable: 4,
        examined_paths: 4,
        partial_reason: None,
        unseen_paths: vec![],
    });
    let out_clean = render_sticky_comment(&input(&empty_pass, Some(&clean_complete)));
    assert!(
        out_clean.contains("## ✅ Auto review: PASS"),
        "clean pass heading:\n{out_clean}"
    );
    assert!(
        out_clean.contains(
            "No blocking issues, warnings, or suggestions found across the 4 changed files."
        ),
        "clean complete prose:\n{out_clean}"
    );
    for (name, text) in [
        ("dp", out_dp),
        ("df", out_df),
        ("fail", out_fail),
        ("p1", out_p1),
        ("clean", out_clean),
    ] {
        assert!(!text.contains('\u{2014}'), "em-dash leaked in {name}");
    }
}

#[test]
fn primary_cards_use_inline_summary_without_h3_and_handle_missing_path() {
    let long_title = "Very long finding title describing an invariant violation across \
                      multiple modules that used to wrap below the disclosure arrow";
    let mut with_loc = clean_finding(long_title, Severity::Blocking, Category::Correctness, 95);
    with_loc.path = Some("src/foo.rs".to_string());
    with_loc.line = Some(12);
    with_loc.line_end = Some(15);

    let mut without_loc = clean_finding("no path", Severity::Warning, Category::Docs, 80);
    without_loc.path = None;
    without_loc.line = None;
    without_loc.line_end = None;
    without_loc.evidence.clear();

    let rev = review(vec![with_loc, without_loc]);
    let m = meta();
    let out = render_sticky_comment(&input(&rev, Some(&m)));
    assert!(
        out.contains(&format!(
            "<details open>\n<summary>🔴 <strong>Blocking · {long_title}</strong> · \
             <code>src/foo.rs:12-15</code></summary>"
        )),
        "inline summary with location:\n{out}"
    );
    assert!(
        out.contains("<details open>\n<summary>🟠 <strong>Warning · no path</strong></summary>"),
        "inline summary without location omits code pill:\n{out}"
    );
    assert!(
        !out.contains("<summary><h3>") && !out.contains("</h3></summary>"),
        "no h3 inside summary:\n{out}"
    );
}

#[test]
fn section_only_dividers_with_multiple_primary_cards_and_suggestions() {
    let rev = Review {
        verdict: Verdict::Fail,
        summary: "summary prose".to_string(),
        findings: vec![
            clean_finding("b1", Severity::Blocking, Category::Correctness, 95),
            clean_finding("w1", Severity::Warning, Category::Performance, 80),
            clean_finding("w2", Severity::Warning, Category::Security, 75),
            clean_finding("s1", Severity::Suggestion, Category::Style, 70),
            clean_finding("s2", Severity::Suggestion, Category::Docs, 60),
        ],
    };
    let mut m = meta();
    m.coverage = Some(caduceus::review::CoverageMeta {
        reviewable: 2,
        diffs_seen: 2,
        unseen: 0,
        deep_read_reviewable: 2,
        examined_paths: 2,
        partial_reason: None,
        unseen_paths: vec![],
    });
    let out = render_sticky_comment(&input(&rev, Some(&m)));

    let findings_start = out
        .find("<details open>\n<summary>🔴 <strong>Blocking · b1</strong>")
        .expect("blocking card");
    let suggestions_start = out
        .find("<details>\n<summary><strong>🟡 Suggestions (2)</strong></summary>")
        .expect("suggestions drawer");
    let details_start = out
        .find("<details>\n<summary>Review details & coverage</summary>")
        .expect("details drawer");
    let footer_start = out
        .find("<sub>`caduceus-engine-1`")
        .expect("provenance footer");

    let before_findings = &out[..findings_start];
    let primary_region = &out[findings_start..suggestions_start];
    let suggestions_region = &out[suggestions_start..details_start];
    let bottom_region = &out[details_start..footer_start];

    assert_eq!(
        before_findings.lines().filter(|&l| l == "---").count(),
        1,
        "one divider before findings:\n{before_findings}"
    );
    assert_eq!(
        primary_region.lines().filter(|&l| l == "---").count(),
        0,
        "no dividers between primary cards or before suggestions:\n{primary_region}"
    );
    assert_eq!(
        suggestions_region.lines().filter(|&l| l == "---").count(),
        2,
        "one divider between suggestion items and one before details drawer:\n{suggestions_region}"
    );
    assert_eq!(
        bottom_region.lines().filter(|&l| l == "---").count(),
        1,
        "one divider before provenance footer:\n{bottom_region}"
    );
}

#[test]
fn smart_auto_collapse_for_warnings_and_blocking() {
    let m = meta();

    let two_warnings = review(vec![
        clean_finding("w1", Severity::Warning, Category::Correctness, 80),
        clean_finding("w2", Severity::Warning, Category::Security, 80),
    ]);
    let out_2w = render_sticky_comment(&input(&two_warnings, Some(&m)));
    assert_eq!(
        out_2w
            .matches("<details open>\n<summary>🟠 <strong>Warning · ")
            .count(),
        2,
        "2 warnings stay open:\n{out_2w}"
    );

    let one_b_two_w = review(vec![
        clean_finding("b1", Severity::Blocking, Category::Correctness, 90),
        clean_finding("w1", Severity::Warning, Category::Correctness, 80),
        clean_finding("w2", Severity::Warning, Category::Security, 80),
    ]);
    let out_1b2w = render_sticky_comment(&input(&one_b_two_w, Some(&m)));
    assert_eq!(
        out_1b2w
            .matches("<details open>\n<summary>🔴 <strong>Blocking · ")
            .count(),
        1,
        "blocking stays open at primary.len() == 3:\n{out_1b2w}"
    );
    assert_eq!(
        out_1b2w
            .matches("<details>\n<summary>🟠 <strong>Warning · ")
            .count(),
        2,
        "warnings collapse at primary.len() == 3:\n{out_1b2w}"
    );

    let three_warnings = review(vec![
        clean_finding("w1", Severity::Warning, Category::Correctness, 80),
        clean_finding("w2", Severity::Warning, Category::Security, 80),
        clean_finding("w3", Severity::Warning, Category::Performance, 80),
    ]);
    let out_3w = render_sticky_comment(&input(&three_warnings, Some(&m)));
    assert_eq!(
        out_3w
            .matches("<details>\n<summary>🟠 <strong>Warning · ")
            .count(),
        3,
        "all 3 warnings collapse:\n{out_3w}"
    );

    let three_blocking = review(vec![
        clean_finding("b1", Severity::Blocking, Category::Correctness, 90),
        clean_finding("b2", Severity::Blocking, Category::Security, 90),
        clean_finding("b3", Severity::Blocking, Category::Performance, 90),
    ]);
    let out_3b = render_sticky_comment(&input(&three_blocking, Some(&m)));
    assert_eq!(
        out_3b
            .matches("<details open>\n<summary>🔴 <strong>Blocking · ")
            .count(),
        3,
        "all 3 blocking stay open:\n{out_3b}"
    );
}

#[test]
fn em_dash_normalised_in_prose_and_title_but_not_code_fences() {
    let mut f = clean_finding(
        "Unchecked input \u{2014} possible panic",
        Severity::Blocking,
        Category::Correctness,
        95,
    );
    f.evidence[0].snippet = "let msg = \"keep \u{2014} snippet\";".to_string();
    let rev = Review {
        verdict: Verdict::Fail,
        summary: "Prose intro \u{2014} check carefully.\n\n\
```rust\n\
// code comment \u{2014} untouched\n\
```\n\n\
~~~text\n\
tilde fence \u{2014} untouched\n\
~~~\n\n\
Closing prose \u{2014} done."
            .to_string(),
        findings: vec![f],
    };
    let m = meta();
    let out = render_sticky_comment(&input(&rev, Some(&m)));
    assert!(
        out.contains("Prose intro - check carefully."),
        "prose em-dash normalised:\n{out}"
    );
    assert!(
        out.contains("Closing prose - done."),
        "trailing prose em-dash normalised:\n{out}"
    );
    assert!(
        out.contains("<strong>Blocking · Unchecked input - possible panic</strong>"),
        "title em-dash normalised:\n{out}"
    );
    assert!(
        out.contains("// code comment \u{2014} untouched"),
        "backtick fence preserved:\n{out}"
    );
    assert!(
        out.contains("tilde fence \u{2014} untouched"),
        "tilde fence preserved:\n{out}"
    );
    assert!(
        out.contains("let msg = \"keep \u{2014} snippet\";"),
        "evidence snippet preserved:\n{out}"
    );
}

#[test]
fn byte_budget_truncation_with_section_only_dividers() {
    let m = meta();
    let mut findings = Vec::new();
    for i in 0..30 {
        let mut f = finding(&format!("primary-{i}"), Severity::Warning);
        f.id = format!("p_{i:032}");
        f.body = "x".repeat(4_096);
        findings.push(f);
    }
    for i in 0..5 {
        let mut f = finding_at(&format!("low-{i}"), Severity::Warning, 20);
        f.id = format!("l_{i:032}");
        f.body = "y".repeat(2_048);
        findings.push(f);
    }
    let rev = Review {
        verdict: Verdict::Pass,
        summary: "overflow test".to_string(),
        findings,
    };
    let mut inp = input(&rev, Some(&m));
    inp.min_display_confidence = Some(40);
    let out = render_sticky_comment(&inp);
    assert!(out.len() <= STICKY_COMMENT_MAX_BYTES, "len {}", out.len());
    assert!(
        out.contains("_Additional findings truncated to fit the comment size limit._"),
        "truncation notice present"
    );
    let first_primary = out
        .find("<details>\n<summary>🟠 <strong>Warning · primary-0</strong>")
        .expect("at least one primary card");
    let below_start = out
        .find("<details>\n<summary><strong>5 findings below 40% confidence")
        .expect("below drawer");
    assert_eq!(
        out[..first_primary].lines().filter(|&l| l == "---").count(),
        1,
        "single divider before findings"
    );
    assert_eq!(
        out[first_primary..below_start]
            .lines()
            .filter(|&l| l == "---")
            .count(),
        0,
        "no divider between primary cards or before below drawer"
    );

    // Below-threshold-only drawer still emits its single leading divider.
    let only_low = review(vec![finding_at("low-only", Severity::Warning, 20)]);
    let mut low_inp = input(&only_low, Some(&m));
    low_inp.min_display_confidence = Some(40);
    let low_out = render_sticky_comment(&low_inp);
    let low_start = low_out
        .find("<details>\n<summary><strong>1 finding below 40% confidence")
        .expect("below drawer");
    assert_eq!(
        low_out[..low_start].lines().filter(|&l| l == "---").count(),
        1,
        "below-only drawer keeps one leading divider:\n{low_out}"
    );
}
