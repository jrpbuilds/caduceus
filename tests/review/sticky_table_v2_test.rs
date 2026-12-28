//! Canonical sticky renderer tests (Phase 1 §1.7 shape, v3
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
        a.contains("## ❌ Auto review: FAIL — **1 blocking** · provisional: no verifier yet"),
        "heading: {a}"
    );
    assert!(a.contains("Reviewed `aaaaaaaaaaaa`"), "meta line: {a}");
    assert!(a.contains("provisional: no verifier yet"), "B7 label: {a}");
}

#[test]
fn table_row_and_details_block_render_together() {
    let review = review(vec![finding("hardcoded secret", Severity::Blocking)]);
    let m = meta();
    let a = render_sticky_comment(&input(&review, Some(&m)));
    assert!(
        a.contains("| 🔴 **Blocking** | main.rs:12 | hardcoded secret |"),
        "table row: {a}"
    );
    assert!(
        a.contains(
            "<details><summary><strong>hardcoded secret</strong><br><strong>Blocking</strong>"
        ),
        "details: {a}"
    );
    assert!(a.contains("```\nlet «redacted»"), "evidence fence: {a}");
    assert!(
        a.contains("**Remediation:**\n\nuse env"),
        "remediation: {a}"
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
    assert!(a.contains("### 💰 Spend & tokens"), "spend heading: {a}");
    assert!(
        a.contains("| Finder | `test-model` | — | — | — |"),
        "finder row: {a}"
    );
    assert!(
        a.contains("| **Total** | | **150** | **—** | **3** |"),
        "pooled total: {a}"
    );
    assert!(
        a.contains("Engine `caduceus-engine-1` · 3 tool calls"),
        "provenance line: {a}"
    );

    let b = render_sticky_comment(&input(&review, None));
    assert!(!b.contains("Spend & tokens"), "no meta, no footer: {b}");
    assert!(!b.contains("tool calls"), "no meta, no provenance: {b}");
    // T-m1: meta == None still carries the provisional marker
    // (native rows are gate-off by construction).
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
    // Every surviving table row has its details block.
    let rows = a.matches("🟠 **Warning** |").count();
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
    let a = render_sticky_comment(&input(&review, Some(&m)));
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
    let a = render_sticky_comment(&input(&review, None));
    assert!(!a.contains("| Severity |"), "no table: {a}");
    assert!(
        a.contains("## ❌ Auto review: FAIL"),
        "heading still renders: {a}"
    );
}

/// Spec M11: rows are contiguous (an interleaved details block
/// would terminate the GFM table after row 1); all rows render
/// before all details blocks.
#[test]
fn all_rows_render_contiguously_before_any_details() {
    let review = review(vec![
        finding("first bug", Severity::Blocking),
        finding("second bug", Severity::Warning),
    ]);
    let m = meta();
    let a = render_sticky_comment(&input(&review, Some(&m)));
    let row1 = a.find("first bug").expect("row 1 title");
    let row2 = a.find("second bug").expect("row 2 title");
    let details1 = a.find("<details>").expect("first details");
    // The second title occurrence is inside details; the TABLE
    // row for finding 2 must sit before the first <details>.
    let row2_table = a
        .find("| 🟠 **Warning** | main.rs:12 | second bug |")
        .expect("table row 2");
    assert!(row1 < row2_table, "rows in order");
    assert!(
        row2_table < details1,
        "row 2 before first details block:\n{a}"
    );
    let _ = row2;
    assert_eq!(a.matches("<details>").count(), 2, "both details render");
}

/// Security M2: a crafted evidence path (backtick, `</details>`,
/// fake marker) and a `</summary>` in the title cannot reshape
/// the comment.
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
        1,
        "only the renderer's own closer:\n{a}"
    );
    assert!(
        !a.contains("</summary> injected"),
        "summary closer neutralised:\n{a}"
    );
    assert!(
        a.contains("src/'"),
        "backtick in evidence path escaped:\n{a}"
    );
    // N4: whitespace/slash tag variants are broken too.
    let mut f2 = finding("x </details > y <details/> z", Severity::Warning);
    f2.body = "a </details > b <summary> c".to_string();
    let review2 = review(vec![f2]);
    let a2 = render_sticky_comment(&input(&review2, Some(&m)));
    assert!(!a2.contains("</details >"), "variant closer broken:\n{a2}");
    assert!(!a2.contains("<details/>"), "variant opener broken:\n{a2}");
    assert!(
        !a2.contains("b <summary> c"),
        "summary opener in body text broken (renderer-emitted tags aside):\n{a2}"
    );
    // N3: credential-shaped path components redact at display.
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
    // Footer cell value carrying a backtick run (delimiters must survive).
    m.engine_version = "eng```ine".to_string();
    let a = render_sticky_comment(&input(&base_review, Some(&m)));

    assert_eq!(
        a.matches("<!-- caduceus-auto-review").count(),
        2,
        "exactly head+tail markers:\n{a}"
    );
    assert!(!a.contains("`code`"), "title backtick survived:\n{a}");
    assert!(a.contains("'code'"), "title backtick neutralised:\n{a}");
    assert!(!a.contains("`weird`"), "path backtick survived:\n{a}");
    assert!(a.contains("'weird'"), "path backtick neutralised:\n{a}");
    assert!(
        !a.contains("eng```ine"),
        "footer backtick run survived:\n{a}"
    );
    // The footer's own code-span delimiters are format literals, not cell
    // content — they must still wrap the (now backtick-free) value.
    assert!(
        a.contains("Engine `eng"),
        "provenance delimiters intact:\n{a}"
    );
}

#[test]
fn multibyte_lowercase_shift_neutralises_without_panic() {
    // Security round-3 audit: the neutraliser searched a
    // `to_lowercase()` copy and applied byte offsets to the
    // original. U+212A (KELVIN SIGN) lowercases to 'k' (3 bytes
    // → 1), shifting offsets mid-char in the original — pre-fix
    // this panicked while slicing. The needle must still break.
    let m = meta();
    let f = finding("\u{212a}</details> tail", Severity::Warning);
    let rev = review(vec![f]);
    let a = render_sticky_comment(&input(&rev, Some(&m)));
    assert!(
        a.contains("\u{200b}/details>"),
        "needle broken after multibyte prefix:\n{a}"
    );
    assert!(
        !a.contains("\u{212a}</details>"),
        "raw hostile sequence must not survive:\n{a}"
    );
}

// ---------------------------------------------------------------------------
// Phase 2 canonical-renderer pins: provisional matrix (T14/T22),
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

    // Blind run → em dash (unchanged).
    let mut m = meta();
    m.usage = None;
    m.usage_calls_total = 4;
    let a = render_sticky_comment(&input(&rev, Some(&m)));
    assert!(a.contains("| **Total** | | **—** |"), "blind:\n{a}");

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
    // line (#811) renders pooled spend at cents level with
    // no ceiling clause (rung split stays in capture).
    let mut m = meta();
    m.usd_pooled_micro = 1_500_000;
    m.usd_computed_micro = 1_500_000;
    let a = render_sticky_comment(&input(&rev, Some(&m)));
    assert!(a.contains("| Cost USD |"), "usd column:\n{a}");
    assert!(
        a.contains("| **Total** | | **150** | **—** | **3** | **$1.50** |"),
        "pooled usd total:\n{a}"
    );
    assert!(a.contains("Cost $1.50\n"), "computed-only usd line:\n{a}");

    // Ceiling set → judged vs ceiling in compact cents form.
    m.usd_ceiling_micro = 2_500_000;
    let a = render_sticky_comment(&input(&rev, Some(&m)));
    assert!(
        a.contains("Cost $1.50 / $2.50"),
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
    // Discriminating migrated-row pin (A3 M2): usage present with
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
            "[main.rs:12](https://github.com/jrpbuilds/caduceus/blob/{SHA}/src/main.rs#L12)"
        )),
        "table location links to the reviewed SHA"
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
            "[key.rs:12](https://github.com/jrpbuilds/caduceus/blob/{SHA}/fixtures/%C2%ABredacted%C2%BB/key.rs#L12)"
        )),
        "display is the redacted basename; href keeps the full redacted path"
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
        a.contains("[x).rs:12]("),
        "basename display carries no path text that could terminate the link early"
    );
    assert!(
        a.contains(&format!(
            "](https://github.com/jrpbuilds/caduceus/blob/{SHA}/src/"
        )),
        "link destination is the blob URL at the reviewed SHA"
    );
}

#[test]
fn range_location_links_and_displays_span() {
    let mut f = finding("ranged", Severity::Warning);
    f.line_end = Some(20);
    f.evidence[0].line_end = 15;
    let rev = review(vec![f]);
    let m = meta();
    let mut inp = input(&rev, Some(&m));
    inp.repo_full_name = Some("jrpbuilds/caduceus");
    let a = render_sticky_comment(&inp);
    assert!(
        a.contains(&format!(
            "[main.rs:12-20](https://github.com/jrpbuilds/caduceus/blob/{SHA}/src/main.rs#L12-L20)"
        )),
        "range display and anchor in table cell"
    );
    assert!(
        a.contains(&format!(
            "**[`src/main.rs:12-15`](https://github.com/jrpbuilds/caduceus/blob/{SHA}/src/main.rs#L12-L15)**"
        )),
        "evidence locator links the span"
    );

    // Single-line evidence collapses to a plain #L anchor.
    let rev = review(vec![finding("single", Severity::Warning)]);
    let mut inp = input(&rev, Some(&m));
    inp.repo_full_name = Some("jrpbuilds/caduceus");
    let a = render_sticky_comment(&inp);
    assert!(
        a.contains(&format!(
            "**[`src/main.rs:12-12`](https://github.com/jrpbuilds/caduceus/blob/{SHA}/src/main.rs#L12)**"
        )),
        "single-line evidence anchor"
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
            "[main.rs](https://github.com/jrpbuilds/caduceus/blob/{SHA}/src/main.rs)"
        )),
        "path-only location links to the blob root"
    );
    let row = a
        .lines()
        .find(|line| line.starts_with("| 🟠 **Warning** | [main.rs]("))
        .expect("linked path-only row present");
    assert!(
        !row.contains('#'),
        "no line anchor on the path-only row link"
    );
}

#[test]
fn no_path_stays_em_dash() {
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
        a.contains("| 🟠 **Warning** | — |"),
        "em-dash location cell"
    );
    assert!(!a.contains("href"), "no anchor without a path");

    // Slug absent: plain-text fallback, no blob links anywhere.
    let rev = review(vec![finding("plain", Severity::Warning)]);
    let a = render_sticky_comment(&input(&rev, Some(&m)));
    assert!(
        !a.contains("github.com/jrpbuilds/caduceus/blob"),
        "no blob links without a slug"
    );
    assert!(
        a.contains("| 🟠 **Warning** | main.rs:12 |"),
        "plain location cell without a slug"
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
                "](https://github.com/jrpbuilds/caduceus/blob/{SHA}/{encoded}#L3)"
            )),
            "path segment percent-encoded"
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
        a.contains("<strong>hardcoded secret</strong><br><strong>Blocking</strong>"),
        "title-first summary with bold severity word on the meta line"
    );
    assert!(
        a.contains(&format!(
            "<a href=\"https://github.com/jrpbuilds/caduceus/blob/{SHA}/src/main.rs#L12\">src/main.rs:12</a>"
        )),
        "HTML anchor location in summary"
    );
    assert!(
        a.contains("</summary>\n\n**Finding — hardcoded secret**\n\nbody text"),
        "finding label (full title) after summary"
    );
    assert!(
        a.contains("**Evidence**\n\n**[`src/main.rs:12-12`]"),
        "bold linked evidence heading"
    );
    assert!(
        a.contains("**Repro (scenario):**\n\nsteps to reproduce"),
        "repro label owns its paragraph"
    );
    assert!(
        a.contains("**Remediation:**\n\nuse env"),
        "remediation label owns its paragraph"
    );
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
        a.matches("\n---\n\n").count(),
        0,
        "Mockup A removes separators between details blocks:\n{a}"
    );
    assert_eq!(a.matches("<details>").count(), 3, "all blocks render");
}

#[test]
fn footer_is_spend_table_with_provenance_line() {
    let rev = review(vec![finding("x", Severity::Warning)]);
    let m = meta();
    let a = render_sticky_comment(&input(&rev, Some(&m)));
    assert!(a.contains("### 💰 Spend & tokens"), "spend heading:\n{a}");
    assert!(
        a.contains("| Stage | Model | Tokens | Cached | Tools |"),
        "spend table header:\n{a}"
    );
    let provenance = a
        .lines()
        .find(|line| line.contains("Engine `caduceus-engine-1`"))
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
    // #811: the billed-equivalent essay line is removed from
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
    // Boundaries 39/40 and 69/70 (#829): at threshold 40 the
    // 39 lands in the collapsed section and 40 stays above;
    // at 70 the 69 collapses and 70 stays above. Above-
    // threshold rendering (table + details) is unchanged, and
    // exact confidence survives in the expanded detail.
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
        .find("1 finding(s) below confidence 40% (Medium and above)")
        .expect("collapsed heading at 40");
    let (above40, below40) = out40.split_at(split);
    assert!(
        above40.contains("| Severity | Location | Issue |"),
        "table present above threshold"
    );
    assert!(above40.contains("conf-forty"), "40 stays above");
    assert!(!above40.contains("conf-thirty-nine"), "39 not above");
    assert!(below40.contains("conf-thirty-nine"), "39 inside collapsed");
    assert!(
        below40.contains("confidence 39%"),
        "exact confidence preserved in expanded detail"
    );
    assert!(
        split > out40.find("conf-forty").unwrap(),
        "collapsed section sits after above-threshold details"
    );

    let mut input70 = input(&review, Some(&m));
    input70.min_display_confidence = Some(70);
    let out70 = render_sticky_comment(&input70);
    let split70 = out70
        .find("3 finding(s) below confidence 70% (High only)")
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
    // Every finding below the threshold: no table renders, but
    // the collapsed heading/count stays visible so the sticky
    // never reads as clean.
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
        !out.contains("| Severity | Location | Issue |"),
        "no above-threshold table: {out}"
    );
    assert!(
        out.contains("2 finding(s) below confidence 40% (Medium and above)"),
        "collapsed count heading visible (never reads clean): {out}"
    );
    assert!(
        out.contains("confidence 30%") && out.contains("confidence 20%"),
        "exact confidences preserved inside: {out}"
    );
}

#[test]
fn huge_below_threshold_set_stays_within_sticky_cap() {
    // F1 (#829): near the merge cap of verbose below-threshold
    // findings, details admit against the remaining budget
    // inside the collapsed block — the whole render stays
    // within STICKY_COMMENT_MAX_BYTES with heading+count
    // present and an omission note inside the block (a fully
    // pre-rendered block would overflow the cap outright).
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
        .find("100 finding(s) below confidence 40% (Medium and above)")
        .expect("collapsed heading survives at cap");
    let (above, below) = out.split_at(split);
    assert!(
        above.contains("conf-ninety"),
        "above-threshold finding renders"
    );
    assert!(
        below.contains("more below-threshold finding(s) omitted: sticky size cap"),
        "omission noted inside the block: {below:.200}"
    );
    assert!(
        below.contains("confidence 30%"),
        "admitted collapsed details carry exact confidence"
    );
}

#[test]
fn above_heavy_render_stays_within_sticky_cap() {
    // F1 residual (#829): above-threshold units sized to fill
    // a good part of the budget plus a huge verbose below set.
    // The below loop must charge the emitted units against
    // its budget — admitting against uncharged remaining
    // double-spends and overflows the cap (this pin is red
    // on the pre-charge logic by construction).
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
        .find("100 finding(s) below confidence 40% (Medium and above)")
        .expect("collapsed heading survives at cap");
    let (above, below) = out.split_at(split);
    assert!(
        above.contains("above-000"),
        "above-threshold findings render in the table/details"
    );
    assert!(
        below.contains("more below-threshold finding(s) omitted: sticky size cap"),
        "omission noted inside the block: {below:.200}"
    );
    assert!(
        below.contains("confidence 30%"),
        "some collapsed details admitted within the charged budget"
    );
}

#[test]
fn below_threshold_details_admit_to_true_budget_boundary() {
    // The omission-note reserve is charged exactly once (in
    // collapsed_reserve, outside the admission budget). The
    // below loop must admit against that true budget: sized
    // so every details block fits the remaining budget
    // exactly, all findings admit and no omission note is
    // emitted. A second per-finding reserve would break
    // admission early and blame the size cap for findings
    // that physically fit.
    let m = meta();
    let mut big = finding_at("low-big", Severity::Warning, 30);
    big.id = "f-low-big".to_string();
    big.body = "x".repeat(64170);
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
    // low-big + low-mid exactly fill the true remaining
    // budget; low-tail legitimately omits. Re-reserving the
    // note inside the loop would break admission at
    // low-mid (a non-final finding) even though it fits.
    for title in ["low-big", "low-mid"] {
        assert!(
            out.contains(title),
            "{title} admitted inside collapsed section (len {}): {out:.200}",
            out.len()
        );
    }
}

// ---------------------------------------------------------------------------
// W-F-A golden fixtures (PR-A2). Goldens captured from the base
// (pre-extraction) renderer; see `a2_capture_goldens` history in
// the A2 build report. Full-meta fixture exercises every spend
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
        .find("### 💰 Spend & tokens")
        .expect("spend heading present");
    let end = body
        .rfind(&marker_for_generation(1))
        .expect("tail marker present");
    &body[start..end]
}

const GOLDEN_FULL_ON: &str = r##"<!-- caduceus-auto-review gen=1 -->

## ❌ Auto review: FAIL — **1 blocking** · provisional: no verifier yet
Reviewed `aaaaaaaaaaaa`
one blocking issue

| Severity | Location | Issue |
| --- | --- | --- |
| 🔴 **Blocking** | main.rs:12 | hardcoded secret |

<details><summary><strong>hardcoded secret</strong><br><strong>Blocking</strong> · src/main.rs:12 · security · confidence 90%</summary>

**Finding — hardcoded secret**

body text

**Evidence**

`src/main.rs:12-12`

```
let «redacted»
```

**Remediation:**

use env

</details>


### 💰 Spend & tokens

| Stage | Model | Tokens | Cached | Tools | Cost USD |
| --- | --- | --- | --- | --- | --- |
| Finder | `test-model` | 1,500 | 200 | 17 | $0.12 |
| Verifier | `verifier-model/2` | 2,700 | 300 | 0 | $0.24 |
| Synth | `synth-model:3` | 3,900 | 400 | 0 | $0.36 |
| **Total** | | **150** | **900** | **17** | **$0.72** |

Cost $0.72 / $1.00
Input 100 · Output 50 · Cached 900
Engine `caduceus-engine-1` · 17 tool calls · ⏱ 2m 5s

<!-- caduceus-auto-review gen=1 -->
"##;

const GOLDEN_FULL_OFF: &str = r##"<!-- caduceus-auto-review gen=1 -->

## ❌ Auto review: FAIL — **1 blocking** · provisional: no verifier yet
Reviewed `aaaaaaaaaaaa`
one blocking issue

| Severity | Location | Issue |
| --- | --- | --- |
| 🔴 **Blocking** | main.rs:12 | hardcoded secret |

<details><summary><strong>hardcoded secret</strong><br><strong>Blocking</strong> · src/main.rs:12 · security · confidence 90%</summary>

**Finding — hardcoded secret**

body text

**Evidence**

`src/main.rs:12-12`

```
let «redacted»
```

**Remediation:**

use env

</details>


Engine `caduceus-engine-1` · 17 tool calls · ⏱ 2m 5s

<!-- caduceus-auto-review gen=1 -->
"##;

const FOOTER_FULL: &str = r##"### 💰 Spend & tokens

| Stage | Model | Tokens | Cached | Tools | Cost USD |
| --- | --- | --- | --- | --- | --- |
| Finder | `test-model` | 1,500 | 200 | 17 | $0.12 |
| Verifier | `verifier-model/2` | 2,700 | 300 | 0 | $0.24 |
| Synth | `synth-model:3` | 3,900 | 400 | 0 | $0.36 |
| **Total** | | **150** | **900** | **17** | **$0.72** |

Cost $0.72 / $1.00
Input 100 · Output 50 · Cached 900
Engine `caduceus-engine-1` · 17 tool calls · ⏱ 2m 5s

"##;

const FOOTER_NO_USD: &str = r##"### 💰 Spend & tokens

| Stage | Model | Tokens | Cached | Tools |
| --- | --- | --- | --- | --- |
| Finder | `test-model` | 1,500 | 200 | 17 |
| Verifier | `verifier-model/2` | 2,700 | 300 | 0 |
| Synth | `synth-model:3` | 3,900 | 400 | 0 |
| **Total** | | **150** | **900** | **17** |

Input 100 · Output 50 · Cached 900
Engine `caduceus-engine-1` · 17 tool calls · ⏱ 2m 5s

"##;

const FOOTER_CEILING_ONLY: &str = r##"### 💰 Spend & tokens

| Stage | Model | Tokens | Cached | Tools | Cost USD |
| --- | --- | --- | --- | --- | --- |
| Finder | `test-model` | 1,500 | 200 | 17 | — |
| Verifier | `verifier-model/2` | 2,700 | 300 | 0 | — |
| Synth | `synth-model:3` | 3,900 | 400 | 0 | — |
| **Total** | | **150** | **900** | **17** | **$0.00** |

Cost $0.00 / $1.00
Input 100 · Output 50 · Cached 900
Engine `caduceus-engine-1` · 17 tool calls · ⏱ 2m 5s

"##;

const FOOTER_POOLED_ONLY: &str = r##"### 💰 Spend & tokens

| Stage | Model | Tokens | Cached | Tools | Cost USD |
| --- | --- | --- | --- | --- | --- |
| Finder | `test-model` | 1,500 | 200 | 17 | — |
| Verifier | `verifier-model/2` | 2,700 | 300 | 0 | — |
| Synth | `synth-model:3` | 3,900 | 400 | 0 | — |
| **Total** | | **150** | **900** | **17** | **$0.72** |

Cost $0.72
Input 100 · Output 50 · Cached 900
Engine `caduceus-engine-1` · 17 tool calls · ⏱ 2m 5s

"##;

const FOOTER_NO_USAGE: &str = r##"### 💰 Spend & tokens

| Stage | Model | Tokens | Cached | Tools | Cost USD |
| --- | --- | --- | --- | --- | --- |
| Finder | `test-model` | — | — | — | $0.12 |
| Verifier | `verifier-model/2` | — | — | — | $0.24 |
| Synth | `synth-model:3` | — | — | — | $0.36 |
| **Total** | | **—** | **900** | **17** | **$0.72** |

Cost $0.72 / $1.00
Cached 900
Engine `caduceus-engine-1` · 17 tool calls · ⏱ 2m 5s

"##;

const FOOTER_MIGRATED: &str = r##"### 💰 Spend & tokens

| Stage | Model | Tokens | Cached | Tools | Cost USD |
| --- | --- | --- | --- | --- | --- |
| Finder | `test-model` | 1,500 | 200 | — | $0.12 |
| Verifier | `verifier-model/2` | 2,700 | 300 | — | $0.24 |
| Synth | `synth-model:3` | 3,900 | 400 | — | $0.36 |
| **Total** | | **150** | **—** | **17** | **$0.72** |

Cost $0.72 / $1.00
Input 100 · Output 50
Engine `caduceus-engine-1` · 17 tool calls · ⏱ 2m 5s

"##;

const FOOTER_INCOMPLETE_CACHE: &str = r##"### 💰 Spend & tokens

| Stage | Model | Tokens | Cached | Tools | Cost USD |
| --- | --- | --- | --- | --- | --- |
| Finder | `test-model` | 1,500 | ~200 | 17 | $0.12 |
| Verifier | `verifier-model/2` | 2,700 | ~300 | 0 | $0.24 |
| Synth | `synth-model:3` | 3,900 | ~400 | 0 | $0.36 |
| **Total** | | **150** | **~900** | **17** | **$0.72** |

Cost $0.72 / $1.00
Input 100 · Output 50 · Cached ~900
Engine `caduceus-engine-1` · 17 tool calls · ⏱ 2m 5s

"##;

#[test]
fn w_f_a1_golden_equality_spend_on() {
    let rev = review(vec![finding("hardcoded secret", Severity::Blocking)]);
    let full = full_meta();
    let body = render_sticky_comment(&input(&rev, Some(&full)));
    assert_eq!(body, GOLDEN_FULL_ON);
    assert!(
        body.contains(&caduceus::review::render_spend_block(&full)),
        "extractor block verbatim in sticky body"
    );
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
        body.contains("Engine `caduceus-engine-1` · 17 tool calls · ⏱ 2m 5s"),
        "provenance line + separator quirk intact: {body}"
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
    assert_eq!(body.len(), 41_065, "truncation point unmoved");
    let tail = format!("{FOOTER_FULL}{}\n", marker_for_generation(1));
    assert!(
        body.ends_with(&tail),
        "footer byte-equal at truncation tail"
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
        assert!(
            golden.starts_with(block.as_str()),
            "extractor block is the golden region head"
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
