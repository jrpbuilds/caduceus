//! Mockup A (verdict-first) pins for the canonical v3
//! sticky renderer: emoji verdict heading with counts, muted
//! meta line, degraded alert placement, three-column findings
//! table with category/confidence in the details summaries, no
//! thematic-break separators, and the Spend & tokens footer.
//! The retained v1 renderer must keep its legacy shape.

use std::collections::BTreeMap;
use std::path::Path;
use std::process::Command;

use caduceus::config::PublicationMode;
use caduceus::infra::config::{review_usd_rates, Config, RawEnv, UsdRateSource, UsdRates};
use caduceus::infra::error::CaduceusResult;
use caduceus::llm::client::ChatClient;
use caduceus::llm::pricing::{store_pricing_cache, CachedPricing, PRICING_CACHE_SCHEMA_VERSION};
use caduceus::llm::types::{ChatRequest, ChatResponse, ToolCall};
use caduceus::repo::mirror::BareMirror;
use caduceus::review::engine::prep::{build_prep, PrepBundle, PrepInputs};
use caduceus::review::engine::r#loop::LoopBudgets;
use caduceus::review::engine::synth::SYNTH_INSTRUCTION;
use caduceus::review::engine::tools::RepoTools;
use caduceus::review::engine::{run_engine, EngineInputs};
use caduceus::worktree::GitRunner;
use tokio_util::sync::CancellationToken;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

#[path = "../fixtures/mod.rs"]
mod fixtures;
#[path = "../fixtures/git_commit.rs"]
pub mod git_commit;

use caduceus::review::sticky_comment::{
    marker_for_generation, render_sticky_comment, RenderInput, STICKY_COMMENT_MAX_BYTES,
};
use caduceus::review::{
    Category, CoverageMeta, Evidence, Finding, LaneFailureRecord, RepositoryId, Review,
    ReviewTarget, RunMeta, Severity, TokenUsage, Verdict,
};
use fixtures::{tempdir, FakeClient};
use git_commit::run_command as run824_command;

const SHA: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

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

fn gated_meta() -> RunMeta {
    let mut m = meta();
    m.gate_ran = true;
    m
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
            snippet: "let x = 1;".to_string(),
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

fn fail_review(findings: Vec<Finding>) -> Review {
    Review {
        verdict: Verdict::Fail,
        summary: "one blocking issue".to_string(),
        findings,
    }
}

fn pass_review(findings: Vec<Finding>) -> Review {
    Review {
        verdict: Verdict::Pass,
        summary: "gated findings confirmed".to_string(),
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
fn verdict_line_pass_carries_counts() {
    let review = pass_review(vec![
        finding("w1", Severity::Warning),
        finding("w2", Severity::Warning),
        finding("w3", Severity::Warning),
        finding("s1", Severity::Suggestion),
    ]);
    let m = gated_meta();
    let a = render_sticky_comment(&input(&review, Some(&m)));
    assert!(
        a.contains("## ✅ Auto review: PASS — **3 warnings, 1 suggestion**"),
        "verdict line:\n{a}"
    );
}

#[test]
fn verdict_line_fail_blocking_singular_and_provisional() {
    let review = fail_review(vec![finding("hardcoded secret", Severity::Blocking)]);
    let m = meta(); // gate_ran=false → provisional
    let a = render_sticky_comment(&input(&review, Some(&m)));
    assert!(
        a.contains("## ❌ Auto review: FAIL — **1 blocking** · provisional: no verifier yet"),
        "verdict line:\n{a}"
    );

    // Singular warning/suggestion counts stay singular.
    let review_all = fail_review(vec![
        finding("b", Severity::Blocking),
        finding("w", Severity::Warning),
        finding("s", Severity::Suggestion),
    ]);
    let m = gated_meta();
    let a = render_sticky_comment(&input(&review_all, Some(&m)));
    assert!(
        a.contains("## ❌ Auto review: FAIL — **1 blocking, 1 warning, 1 suggestion**"),
        "singular counts:\n{a}"
    );
}

#[test]
fn verdict_line_clean_pass_has_no_counts_suffix() {
    let review = pass_review(vec![]);
    let m = gated_meta();
    let a = render_sticky_comment(&input(&review, Some(&m)));
    let heading = a
        .lines()
        .find(|line| line.starts_with("## "))
        .expect("verdict heading present");
    assert_eq!(heading, "## ✅ Auto review: PASS");
}

#[test]
fn meta_line_links_short_sha_with_repo() {
    let review = pass_review(vec![finding("w", Severity::Warning)]);
    let m = gated_meta();
    let mut inp = input(&review, Some(&m));
    inp.repo_full_name = Some("jrpbuilds/caduceus");
    let a = render_sticky_comment(&inp);
    assert!(
        a.contains(&format!(
            "Reviewed [`aaaaaaaaaaaa`](https://github.com/jrpbuilds/caduceus/commit/{SHA})"
        )),
        "linked short SHA meta line:\n{a}"
    );
}

#[test]
fn meta_line_plain_short_sha_without_repo() {
    let review = pass_review(vec![finding("w", Severity::Warning)]);
    let m = gated_meta();
    let a = render_sticky_comment(&input(&review, Some(&m)));
    assert!(a.contains("Reviewed `aaaaaaaaaaaa`"), "meta line:\n{a}");
    assert!(
        !a.contains("Reviewed SHA:"),
        "40-char SHA wall retired:\n{a}"
    );
}

#[test]
fn meta_line_names_stopped_lanes_only_when_present() {
    let review = pass_review(vec![finding("w", Severity::Warning)]);
    let mut m = gated_meta();
    m.lane_failures = vec![LaneFailureRecord {
        lane: "core".to_string(),
        class: "terminal".to_string(),
        message: "boom".to_string(),
    }];
    let a = render_sticky_comment(&input(&review, Some(&m)));
    assert!(
        a.contains("1 lane stopped: core (terminal)"),
        "singular lane stop:\n{a}"
    );

    let mut m = gated_meta();
    m.lane_failures = vec![
        LaneFailureRecord {
            lane: "core".to_string(),
            class: "terminal".to_string(),
            message: "boom".to_string(),
        },
        LaneFailureRecord {
            lane: "docs".to_string(),
            class: "infrastructure".to_string(),
            message: "down".to_string(),
        },
    ];
    let a = render_sticky_comment(&input(&review, Some(&m)));
    assert!(
        a.contains("2 lanes stopped: core (terminal), docs (infrastructure)"),
        "plural lane stops:\n{a}"
    );

    // Routine all-clean run: the meta line stays silent.
    let m = gated_meta();
    let a = render_sticky_comment(&input(&review, Some(&m)));
    assert!(!a.contains("lane stopped"), "clean lanes:\n{a}");
}

#[test]
fn degraded_alert_sits_under_header_not_in_footer() {
    let review = fail_review(vec![finding("hardcoded secret", Severity::Blocking)]);
    let mut m = gated_meta();
    m.degraded_reason = Some("loop exhausted".to_string());
    let a = render_sticky_comment(&input(&review, Some(&m)));
    assert!(
        a.contains("> [!WARNING]\n> **Incomplete review:** loop exhausted"),
        "degraded alert:\n{a}"
    );
    let alert = a.find("> [!WARNING]").expect("alert present");
    let summary = a.find("one blocking issue").expect("summary present");
    let table = a.find("| Severity |").expect("table present");
    assert!(alert < summary, "alert before summary:\n{a}");
    assert!(summary < table, "summary before table:\n{a}");
    let footer = &a[a.find("### 💰 Spend & tokens").expect("footer present")..];
    assert!(
        !footer.contains("Degraded"),
        "degraded reason left the footer:\n{a}"
    );
}

#[test]
fn findings_table_is_three_columns_and_contiguous() {
    let review = fail_review(vec![
        finding("first bug", Severity::Blocking),
        finding("second bug", Severity::Warning),
    ]);
    let m = gated_meta();
    let a = render_sticky_comment(&input(&review, Some(&m)));
    assert!(
        a.contains("| Severity | Location | Issue |\n| --- | --- | --- |"),
        "three-column header:\n{a}"
    );
    assert!(
        a.contains("| 🔴 **Blocking** | main.rs:12 | first bug |"),
        "blocking row:\n{a}"
    );
    // M11: every table row precedes the first details block.
    let row2 = a
        .find("| 🟠 **Warning** | main.rs:12 | second bug |")
        .expect("warning row present");
    let details = a.find("<details>").expect("details present");
    assert!(row2 < details, "rows contiguous before details:\n{a}");
}

#[test]
fn details_summary_carries_category_and_confidence() {
    let review = fail_review(vec![finding("leased conn", Severity::Warning)]);
    let m = gated_meta();
    let a = render_sticky_comment(&input(&review, Some(&m)));
    assert!(
        a.contains(
            "<summary><strong>leased conn</strong><br><strong>Warning</strong> · \
             src/main.rs:12 · security · confidence 90%</summary>"
        ),
        "details summary (title-first, meta line 2):\n{a}"
    );
}

#[test]
fn no_thematic_breaks_between_details_blocks() {
    let review = pass_review(vec![
        finding("one", Severity::Warning),
        finding("two", Severity::Warning),
        finding("three", Severity::Warning),
    ]);
    let m = gated_meta();
    let a = render_sticky_comment(&input(&review, Some(&m)));
    assert_eq!(a.matches("\n---\n\n").count(), 0, "no separators:\n{a}");
    assert_eq!(a.matches("<details>").count(), 3, "all blocks render");
}

#[test]
fn footer_tokens_only_table_and_provenance_line() {
    let review = pass_review(vec![finding("w", Severity::Warning)]);
    let m = meta();
    let a = render_sticky_comment(&input(&review, Some(&m)));
    assert!(a.contains("### 💰 Spend & tokens"), "spend heading:\n{a}");
    assert!(
        a.contains("| Stage | Model | Tokens | Cached | Tools |\n| --- | --- | --- | --- | --- |"),
        "tokens-only header:\n{a}"
    );
    assert!(
        a.contains("| Finder | `test-model` | — | — | — |"),
        "finder row:\n{a}"
    );
    assert!(
        a.contains("| Verifier | — | — | — | — |"),
        "absent verifier leg is a dash, never zero:\n{a}"
    );
    assert!(a.contains("| Synth | — | — | — | — |"), "synth row:\n{a}");
    assert!(
        a.contains("| **Total** | | **150** | **—** | **3** |"),
        "pooled total:\n{a}"
    );
    assert!(
        a.contains("Engine `caduceus-engine-1` · 3 tool calls"),
        "provenance line:\n{a}"
    );
    assert!(!a.contains("Cost USD"), "no USD column:\n{a}");
    assert!(!a.contains("⏱"), "no duration without stamps:\n{a}");
}

#[test]
fn footer_usd_column_and_provenance_line() {
    let review = pass_review(vec![finding("w", Severity::Warning)]);
    let mut m = meta();
    m.usd_ceiling_micro = 2_500_000;
    m.usd_pooled_micro = 1_500_000;
    m.usd_computed_micro = 1_500_000;
    let a = render_sticky_comment(&input(&review, Some(&m)));
    assert!(
        a.contains("| Stage | Model | Tokens | Cached | Tools | Cost USD |"),
        "usd header:\n{a}"
    );
    assert!(
        a.contains("| Finder | `test-model` | — | — | — | — |"),
        "per-stage usd absent until split:\n{a}"
    );
    assert!(
        a.contains("| **Total** | | **150** | **—** | **3** | **$1.50** |"),
        "pooled usd total:\n{a}"
    );
    assert!(
        a.contains("Cost $1.50 / $2.50"),
        "usd provenance line:\n{a}"
    );
}

fn stage_usage(total: u64) -> TokenUsage {
    TokenUsage {
        prompt_tokens: Some(total * 2 / 3),
        completion_tokens: Some(total / 3),
        total_tokens: Some(total),
        ..Default::default()
    }
}

#[test]
fn footer_stage_legs_render_per_row_tokens_and_usd() {
    // Pin 1: populated per-stage legs render numbers in
    // the stage rows (tokens grouped, USD at cents level).
    let review = pass_review(vec![finding("w", Severity::Warning)]);
    let mut m = meta();
    m.finder_usage = Some(stage_usage(1_234));
    m.finder_usage.as_mut().expect("finder leg").cache_read = Some(321);
    m.finder_usd_micro = Some(250_000);
    m.finder_tool_calls = Some(1_234);
    m.verifier_usage = Some(stage_usage(56));
    m.verifier_usd_micro = Some(7_500);
    m.verifier_tool_calls = Some(0);
    m.synth_usage = Some(stage_usage(7_890));
    m.synth_usd_micro = Some(1_000_000);
    m.synth_tool_calls = None;
    m.usd_pooled_micro = 1_257_500;
    m.usd_ceiling_micro = 2_500_000;
    let a = render_sticky_comment(&input(&review, Some(&m)));
    assert!(
        a.contains("| Finder | `test-model` | 1,234 | 321 | 1,234 | $0.25 |"),
        "finder leg:\n{a}"
    );
    assert!(
        a.contains("| Verifier | — | 56 | — | 0 | $0.01 |"),
        "verifier leg (cents-rounded):\n{a}"
    );
    assert!(
        a.contains("| Synth | — | 7,890 | — | — | $1.00 |"),
        "synth leg:\n{a}"
    );
}

#[test]
fn footer_absent_stage_legs_render_dash_never_zero() {
    let review = pass_review(vec![finding("w", Severity::Warning)]);
    let mut m = meta();
    m.usd_pooled_micro = 1_500_000;
    m.usd_computed_micro = 1_500_000;
    let a = render_sticky_comment(&input(&review, Some(&m)));
    assert!(
        a.contains("| Finder | `test-model` | — | — | — | — |"),
        "finder dash:\n{a}"
    );
    assert!(
        a.contains("| Verifier | — | — | — | — | — |"),
        "verifier dash:\n{a}"
    );
    assert!(
        a.contains("| Synth | — | — | — | — | — |"),
        "synth dash:\n{a}"
    );
    assert!(
        !a.contains("| Finder | `test-model` | 0 |"),
        "absent tokens is never zero:\n{a}"
    );
    assert!(
        !a.contains("| Finder | `test-model` | — | — | 0 |"),
        "absent tool calls is never zero:\n{a}"
    );
}

#[test]
fn footer_stage_cached_marked_partial_when_coverage_incomplete() {
    // Stage cached sums share the pooled
    // coverage signal — when any response lacked a cache-read
    // leg, stage cells are `~`-marked exactly like the Total
    // cell, never exact-looking partial sums.
    let review = pass_review(vec![finding("w", Severity::Warning)]);
    let mut m = meta();
    m.finder_usage = Some(stage_usage(1_234));
    m.finder_usage.as_mut().expect("finder leg").cache_read = Some(321);
    m.counted_face_tokens = Some(1_469_134);
    m.cached_read_tokens = 321;
    m.cached_read_incomplete_n = 1;
    let a = render_sticky_comment(&input(&review, Some(&m)));
    assert!(
        a.contains("| Finder | `test-model` | 1,234 | ~321 | — |"),
        "stage cached cell marked partial:\n{a}"
    );
    assert!(
        a.contains("**~321**"),
        "total cached cell marked partial:\n{a}"
    );
}

#[test]
fn footer_totals_identical_with_and_without_stage_legs() {
    // Pin 3: stage legs never move the pooled totals —
    // Total row and judged-spend line are identical with and
    // without legs stamped.
    let review = pass_review(vec![finding("w", Severity::Warning)]);
    let mut pooled_only = meta();
    pooled_only.usd_ceiling_micro = 2_500_000;
    pooled_only.usd_pooled_micro = 1_500_000;
    pooled_only.usd_computed_micro = 1_500_000;
    let mut with_legs = pooled_only.clone();
    with_legs.finder_usage = Some(stage_usage(100));
    with_legs.finder_usd_micro = Some(600_000);
    with_legs.finder_tool_calls = Some(12);
    with_legs.verifier_usage = Some(stage_usage(40));
    with_legs.verifier_usd_micro = Some(400_000);
    with_legs.verifier_tool_calls = Some(0);
    with_legs.synth_usage = Some(stage_usage(10));
    with_legs.synth_usd_micro = Some(500_000);
    with_legs.synth_tool_calls = Some(0);
    let a = render_sticky_comment(&input(&review, Some(&pooled_only)));
    let b = render_sticky_comment(&input(&review, Some(&with_legs)));
    let total_line = |s: &str| {
        s.lines()
            .find(|l| l.contains("**Total**"))
            .expect("total row")
            .to_string()
    };
    let judged_line = |s: &str| {
        s.lines()
            .find(|l| l.starts_with("Cost $"))
            .expect("judged line")
            .to_string()
    };
    let provenance_line = |s: &str| {
        s.lines()
            .find(|l| l.starts_with("Engine "))
            .expect("provenance line")
            .to_string()
    };
    assert_eq!(
        total_line(&a),
        total_line(&b),
        "total row unchanged:\n{a}\n---\n{b}"
    );
    assert_eq!(
        judged_line(&a),
        judged_line(&b),
        "judged line unchanged:\n{a}\n---\n{b}"
    );
    assert_eq!(
        provenance_line(&a),
        provenance_line(&b),
        "provenance line unchanged:\n{a}\n---\n{b}"
    );
}

#[test]
fn footer_stage_leg_without_total_renders_qualified_parts() {
    // Warning pin, qualified (option C): a stage leg whose
    // aggregate total was dropped at
    // build (subset sum) renders its prompt/completion
    // parts with the partial qualifier, never a bare
    // figure that looks complete.
    let review = pass_review(vec![finding("w", Severity::Warning)]);
    let mut m = meta();
    m.finder_usage = Some(TokenUsage {
        prompt_tokens: Some(70),
        completion_tokens: Some(45),
        ..Default::default()
    });
    let a = render_sticky_comment(&input(&review, Some(&m)));
    assert!(
        a.contains("| Finder | `test-model` | ≥ prompt 70, completion 45 | — | — |"),
        "qualified parts render:\n{a}"
    );
}

#[test]
fn footer_disjoint_stage_leg_renders_qualified_parts() {
    // Warning pin (option C): the disjoint
    // shape — a blind total-only response (total 10) mixed
    // with a parts-only response (prompt 10, completion
    // 5) — aggregates at build to a parts-only leg whose
    // figure undercounts the stage (≥25 consumed). The
    // footer cell must carry the partial qualifier; a
    // complete leg (total present) in the same render
    // stays unqualified.
    use caduceus::review::engine::synth::stage_legs;
    let usage = |prompt: Option<u64>, completion: Option<u64>, total: Option<u64>| {
        Some(TokenUsage {
            prompt_tokens: prompt,
            completion_tokens: completion,
            total_tokens: total,
            ..Default::default()
        })
    };
    let finder = vec![usage(None, None, Some(10)), usage(Some(10), Some(5), None)];
    let legs = stage_legs(&finder, &[], None, 0, 0, 0);
    let review = pass_review(vec![finding("w", Severity::Warning)]);
    let mut m = meta();
    m.finder_usage = legs.finder_usage;
    m.finder_tool_calls = legs.finder_tool_calls;
    m.verifier_usage = usage(Some(6), Some(4), Some(10));
    let a = render_sticky_comment(&input(&review, Some(&m)));
    assert!(
        a.contains("| Finder | `test-model` | ≥ prompt 10, completion 5 | — | 0 |"),
        "disjoint leg renders qualified parts and complete tool calls:\n{a}"
    );
    assert!(
        a.contains("| Verifier | — | 10 | — | — |"),
        "complete leg renders its bare total:\n{a}"
    );

    // Mixed blind/reporting stage drops tool calls to dash rather
    // than undercounting the blind response.
    let mixed_finder = vec![
        Some(TokenUsage {
            prompt_tokens: Some(10),
            completion_tokens: Some(5),
            total_tokens: Some(15),
            tool_calls: 4,
            ..Default::default()
        }),
        None,
    ];
    let mixed_legs = stage_legs(&mixed_finder, &[], None, 0, 0, 0);
    let mut mixed_meta = meta();
    mixed_meta.finder_usage = mixed_legs.finder_usage;
    mixed_meta.finder_tool_calls = mixed_legs.finder_tool_calls;
    let mixed_render = render_sticky_comment(&input(&review, Some(&mixed_meta)));
    assert!(
        mixed_render.contains("| Finder | `test-model` | 15 | — | — |"),
        "mixed-reporting tool calls render dash:\n{mixed_render}"
    );
}

#[test]
fn footer_partial_total_keeps_partial_qualifier() {
    let review = pass_review(vec![finding("w", Severity::Warning)]);
    let mut m = meta();
    m.usage_calls_total = 10;
    m.usage_prompt_n = 10;
    m.usage_completion_n = 3;
    m.usage_total_n = 10;
    let a = render_sticky_comment(&input(&review, Some(&m)));
    assert!(
        a.contains("| **150 (partial sum over reporting calls)** |"),
        "partial qualifier rides the total cell:\n{a}"
    );
}

#[test]
fn provenance_line_shows_duration_when_stamped() {
    let review = pass_review(vec![finding("w", Severity::Warning)]);
    let stamped: RunMeta = serde_json::from_str(
        r#"{
            "engine_version": "caduceus-engine-1",
            "finder_model": "test-model",
            "verifier_model": null,
            "synth_model": null,
            "usage": {"prompt_tokens": 100, "completion_tokens": 50, "total_tokens": 150},
            "tool_calls": 3,
            "started_at": "2026-01-01T00:00:00Z",
            "finished_at": "2026-01-01T00:04:12Z",
            "migrated_from_schema_version": null,
            "gate_ran": true,
            "lane_failures": [],
            "degraded_reason": null
        }"#,
    )
    .expect("stamped meta parses");
    let a = render_sticky_comment(&input(&review, Some(&stamped)));
    assert!(
        a.contains("Engine `caduceus-engine-1` · 3 tool calls · ⏱ 4m 12s"),
        "duration on provenance line:\n{a}"
    );
}

#[test]
fn words_first_survives_emoji_stripping() {
    let review = fail_review(vec![
        finding("b", Severity::Blocking),
        finding("w", Severity::Warning),
        finding("s", Severity::Suggestion),
    ]);
    let m = gated_meta();
    let a = render_sticky_comment(&input(&review, Some(&m)));
    let stripped: String = a
        .chars()
        .filter(|c| !"✅❌🔴🟠🟡💰⏱".contains(*c))
        .collect();
    for word in [
        "Auto review: FAIL",
        "Blocking",
        "Warning",
        "Suggestion",
        "Spend & tokens",
    ] {
        assert!(stripped.contains(word), "words-first keeps {word}");
    }
}

#[test]
fn markers_head_and_tail_with_update_banner() {
    let review = pass_review(vec![]);
    let m = gated_meta();
    let mut inp = input(&review, Some(&m));
    inp.review_generation = 2;
    let a = render_sticky_comment(&inp);
    let marker = marker_for_generation(2);
    assert!(a.starts_with(&marker), "head marker:\n{a}");
    assert!(a.trim_end().ends_with(&marker), "tail marker:\n{a}");
    assert!(
        a.contains("> [!IMPORTANT]\n> Updated for commit `aaaaaaaaaaaa` (review generation 2)"),
        "update banner unchanged:\n{a}"
    );
}

#[test]
fn byte_budget_truncation_still_holds() {
    let mut findings = Vec::new();
    for i in 0..40 {
        let mut f = finding(&format!("finding {i}"), Severity::Warning);
        f.id = format!("f_{i:032}");
        f.body = "x".repeat(4096);
        findings.push(f);
    }
    let review = pass_review(findings);
    let m = meta();
    let a = render_sticky_comment(&input(&review, Some(&m)));
    assert!(a.len() <= STICKY_COMMENT_MAX_BYTES, "len {}", a.len());
    assert!(
        a.contains("_Additional findings truncated to fit the comment size limit._"),
        "truncation notice present"
    );
    let rows = a.matches("🟠 **Warning** |").count();
    let details = a.matches("<details>").count();
    assert_eq!(rows, details, "rows {rows} vs details {details}");
}

#[test]
fn update_banner_marker_alone_on_its_line() {
    let review = pass_review(vec![]);
    let m = gated_meta();
    let mut inp = input(&review, Some(&m));
    inp.review_generation = 2;
    let a = render_sticky_comment(&inp);
    let lines: Vec<&str> = a.lines().collect();
    assert_eq!(lines[2], "> [!IMPORTANT]");
    assert_eq!(
        lines[3],
        "> Updated for commit `aaaaaaaaaaaa` (review generation 2)"
    );
}

#[test]
fn degraded_bold_lead_marker_alone_and_prefix_stripped() {
    let review = fail_review(vec![finding("x", Severity::Blocking)]);
    // Legacy-prefixed, bare, and case-variant notes all render
    // one bold lead under a marker-alone alert (renderer strips
    // the engine's embedded prefix today; bare notes pass
    // through unchanged once the follow-up strips at source).
    for (note, rendered) in [
        (
            "incomplete review: shared review token pool drained; \
             findings emitted in a final pass",
            "shared review token pool drained; findings emitted in a final pass",
        ),
        (
            "shared review token pool drained; findings emitted in a final pass",
            "shared review token pool drained; findings emitted in a final pass",
        ),
        (
            "Incomplete review: token budget exhausted",
            "token budget exhausted",
        ),
    ] {
        let mut m = gated_meta();
        m.degraded_reason = Some(note.to_string());
        let a = render_sticky_comment(&input(&review, Some(&m)));
        let expected = format!("> [!WARNING]\n> **Incomplete review:** {rendered}");
        assert!(a.contains(&expected), "bold lead for {note:?}:\n{a}");
        assert!(
            !a.contains("> [!WARNING] Degraded"),
            "no same-line alert:\n{a}"
        );
        assert!(
            !a.contains(&format!("incomplete review: {rendered}")),
            "no doubled lead:\n{a}"
        );
    }
}

#[test]
fn spend_footer_off_by_default_keeps_provenance_line() {
    let review = pass_review(vec![finding("w", Severity::Warning)]);
    let m = meta();
    let mut inp = input(&review, Some(&m));
    inp.show_spend = false;
    let a = render_sticky_comment(&inp);
    assert!(!a.contains("Spend & tokens"), "no spend section:\n{a}");
    assert!(!a.contains("**Total**"), "no spend total row:\n{a}");
    assert!(
        a.contains("Engine `caduceus-engine-1` · 3 tool calls"),
        "provenance line stays:\n{a}"
    );
}

#[test]
fn spend_enabled_groups_token_and_usd_figures() {
    let review = pass_review(vec![finding("w", Severity::Warning)]);
    let mut m = meta();
    m.usage.as_mut().expect("usage present").total_tokens = Some(5_357_451);
    m.usd_ceiling_micro = 2_000_000_000_000;
    m.usd_pooled_micro = 1_234_567_890_000;
    let a = render_sticky_comment(&input(&review, Some(&m)));
    assert!(
        a.contains("| **Total** | | **5,357,451** | **—** | **3** | **$1,234,567.89** |"),
        "grouped totals:\n{a}"
    );
    assert!(
        a.contains("Cost $1,234,567.89 / $2,000,000.00"),
        "grouped judged line:\n{a}"
    );
}

#[test]
fn long_titles_truncate_in_table_and_summary_but_not_body() {
    // Reconciliation (budget table): table title cells
    // truncate ~80 chars, expander summaries ~90, both at word
    // boundaries with `…`; the full title survives verbatim at
    // the expander body top. Emoji lives in the table only.
    let title = "Lane-failure coherence check compares host-scrubbed \
                 expectation against unscrubbed container copy, rejecting \
                 exactly the secret-bearing messages host re-scrub is \
                 meant to redact";
    let review = fail_review(vec![finding(title, Severity::Warning)]);
    let m = gated_meta();
    let a = render_sticky_comment(&input(&review, Some(&m)));

    // Summary: title-first, truncated, no severity emoji, bold
    // severity word opens the `<br>` meta line.
    let summary = a
        .split("<summary>")
        .nth(1)
        .and_then(|s| s.split("</summary>").next())
        .expect("summary present");
    assert!(
        summary.starts_with("<strong>Lane-failure coherence check"),
        "title-first summary:\n{summary}"
    );
    assert!(
        summary.contains("<br><strong>Warning</strong>"),
        "{summary}"
    );
    assert!(
        !summary.contains('🟠'),
        "no severity emoji in expander header:\n{summary}"
    );
    let shown_title = summary
        .trim_start_matches("<strong>")
        .split("<br>")
        .next()
        .expect("title segment")
        .trim_end_matches("</strong>");
    assert!(
        shown_title.chars().count() <= 90,
        "summary title within budget: {} chars",
        shown_title.chars().count()
    );
    assert!(
        shown_title.ends_with('…'),
        "word-boundary ellipsis: {shown_title}"
    );
    assert!(
        title.starts_with(shown_title.trim_end_matches('…').trim_end()),
        "truncation is a clean prefix cut: {shown_title}"
    );

    // Body repeats the full title verbatim.
    assert!(
        a.contains(&format!("**Finding — {title}**")),
        "full title at body top:\n{a}"
    );

    // Table row keeps emoji+word; its title cell truncates at 80.
    let row = a
        .lines()
        .find(|l| l.starts_with("| 🟠 **Warning** |"))
        .expect("warning row");
    assert!(row.contains('…'), "table cell truncated:\n{row}");
    assert!(
        !row.contains(title),
        "table cell must not carry the full title"
    );
}

#[test]
fn bolded_synth_summary_survives_renderer_verbatim() {
    // Renderer pin: synth-emitted `**bold**` passes the
    // summary path (redact + neutralise) byte-for-byte.
    let mut review = pass_review(vec![finding("leased conn", Severity::Warning)]);
    review.summary = "**0 blocking · 1 warning** across 1 changed file; 0 skipped.\n\n\
                      **Coverage:** 1 of 1 file examined (1 path read) · \
                      **Lane stops:** none · **Verdict scope:** clean over the examined set\n\n\
                      **Dropped candidates:** none"
        .to_string();
    let expected = review.summary.clone();
    let m = gated_meta();
    let a = render_sticky_comment(&input(&review, Some(&m)));
    assert!(
        a.contains(&expected),
        "bolded summary survives byte-for-byte:\n{a}"
    );
}

#[test]
fn table_cells_break_long_tokens_and_show_basename() {
    // Email fixed-layout squeeze: >20-char tokens
    // get ZWSP after `_`/`/` in table cells; the location cell
    // displays the basename only (href + expander keep the
    // full path).
    let mut f = finding(
        "migration leaves last_published_verdict column null",
        Severity::Warning,
    );
    f.path = Some("src/state/store.rs".to_string());
    f.line = Some(768);
    f.line_end = Some(801);
    let review = fail_review(vec![f]);
    let m = gated_meta();
    let mut inp = input(&review, Some(&m));
    inp.repo_full_name = Some("jrpbuilds/caduceus");
    let a = render_sticky_comment(&inp);
    assert!(
        a.contains("last_\u{200b}published_\u{200b}verdict"),
        "ZWSP break opportunities in the Issue cell:\n{a}"
    );
    assert!(
        a.contains("[store.rs:768-801]("),
        "basename location display:\n{a}"
    );
    assert!(
        a.contains("/src/state/store.rs#L768-L801"),
        "href keeps the full path:\n{a}"
    );
    assert!(
        a.contains("src/state/store.rs:768-801"),
        "expander keeps the full path:\n{a}"
    );
}

// ---------- Footer judged USD from fetched-only meta ----------
//
// The run-shaped leg: meta comes from a real in-process
// `run_engine` under a cache-seeded config (no `usd_rates`
// key anywhere in the YAML), not fabricated stamps. The
// mini-harness below duplicates the engine-loop home's
// construction (separate test crate; same fixture modules).

fn commit824_all(dir: &Path, message: &str) -> String {
    run824_command(Command::new("git").current_dir(dir).args(["add", "-A"]));
    run824_command(Command::new("git").current_dir(dir).args([
        "-c",
        "user.name=Test",
        "-c",
        "user.email=t@t",
        "commit",
        "-q",
        "-m",
        message,
    ]));
    let output = Command::new("git")
        .current_dir(dir)
        .args(["rev-parse", "HEAD"])
        .output()
        .expect("rev-parse");
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

struct Harness824 {
    runner: GitRunner,
    mirror: BareMirror,
    tools: RepoTools,
    target: ReviewTarget,
}

async fn harness824(root: &Path) -> Harness824 {
    let work = root.join("work");
    std::fs::create_dir_all(work.join("src")).expect("mkdir src");
    run824_command(
        Command::new("git")
            .current_dir(&work)
            .args(["init", "-q", "-b", "main"]),
    );
    std::fs::write(work.join("src/main.rs"), "fn main() {}\n").expect("write base");
    let base = commit824_all(&work, "base");
    std::fs::write(
        work.join("src/main.rs"),
        "fn main() {\n    println!(\"world\");\n}\n",
    )
    .expect("write head");
    let head = commit824_all(&work, "head");

    let remote = root.join("remote.git");
    run824_command(Command::new("git").args([
        "clone",
        "--bare",
        "-q",
        &work.to_string_lossy(),
        &remote.to_string_lossy(),
    ]));

    let cfg = Config::test_defaults(root);
    let runner = GitRunner::new(&cfg);
    let remote_url = format!("file://{}", remote.display());
    let mirror = BareMirror::ensure(&runner, &cfg, "o", "r", &remote_url, "main")
        .await
        .expect("ensure mirror");
    mirror.fetch_sha(&runner, &head).await.expect("fetch head");
    let tools = RepoTools::new(mirror.clone(), runner.clone(), &base, &head)
        .await
        .expect("tools");
    let target = ReviewTarget {
        repository: RepositoryId {
            owner: "o".to_string(),
            repo: "r".to_string(),
        },
        pull_request: 7,
        head_sha: head,
        base_sha: base.clone(),
        base_ref: "main".to_string(),
        merge_base: base,
    };
    Harness824 {
        runner,
        mirror,
        tools,
        target,
    }
}

async fn prep824(h: &Harness824) -> PrepBundle {
    build_prep(
        &h.mirror,
        &h.runner,
        &h.target,
        PrepInputs {
            pr_title: "Loop test PR",
            pr_body: "",
            discussion: "",
            prior_findings: Vec::new(),
            cancel: None,
            max_changed_files: caduceus::review::engine::prep::MAX_CHANGED_FILES,
        },
    )
    .await
    .expect("prep")
}

fn inputs824<'a>(cfg: &'a Config, budgets: LoopBudgets) -> EngineInputs<'a> {
    EngineInputs {
        voice_cfg: cfg,
        secret: None,
        instruction: None,
        model: "fake-model".to_string(),
        verifier_model: "fake-verifier".to_string(),
        cancel: None,
        use_tools: true,
        budgets,
        coverage_nudge_prototype: false,
        started_at: None,
        finished_at: None,
        prep_timings: None,
    }
}

const FINDING824_JSON: &str = r#"{"findings":[{"severity":"warning","category":"correctness","confidence":80,"title":"loud print","body":"println in library code","path":"src/main.rs","line":2,"line_end":2,"symbol":null,"evidence":[{"path":"src/main.rs","line_start":2,"line_end":2}],"repro":null,"remediation":null}]}"#;

fn footer824_card(input_nano: u64, cache_read_nano: u64, output_nano: u64) -> UsdRates {
    UsdRates {
        input_nano,
        cache_read_nano,
        cache_write_nano: None,
        output_nano,
        reasoning_nano: None,
        long_context: None,
        context_tiers: Vec::new(),
    }
}

fn full824_usage(
    input_uncached: u64,
    cache_read: u64,
    cache_write: u64,
    output_visible: u64,
    reasoning: u64,
) -> TokenUsage {
    TokenUsage {
        prompt_tokens: Some(input_uncached + cache_read + cache_write),
        completion_tokens: Some(output_visible + reasoning),
        total_tokens: Some(input_uncached + cache_read + cache_write + output_visible + reasoning),
        input_uncached: Some(input_uncached),
        cache_read: Some(cache_read),
        cache_write: Some(cache_write),
        output_visible: Some(output_visible),
        reasoning: Some(reasoning),
        reported_charged_micro_usd: None,
        upstream_micro_usd: None,
        is_byok: None,
        legs_complete: true,
        ..Default::default()
    }
}

fn json824_response(body: &str) -> ChatResponse {
    ChatResponse {
        content: Some(body.to_string()),
        tool_calls: Vec::new(),
        raw_message: None,
        usage: None,
        model: "fake-model".to_string(),
        finish_reason: Some("stop".to_string()),
        http_attempts: 0,
        retry_sleep_ms: 0,
    }
}

/// FakeClient wrapper whose synth replies carry usage (the
/// fixture's synth template is usage-free by design).
struct SynthUsageClient824 {
    inner: FakeClient,
    synth_usage: TokenUsage,
}

impl ChatClient for SynthUsageClient824 {
    fn complete(
        &self,
        request: ChatRequest,
        cancel: Option<CancellationToken>,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = CaduceusResult<ChatResponse>> + Send + '_>,
    > {
        let is_synth = request
            .messages
            .first()
            .and_then(|m| m.content.as_deref())
            .is_some_and(|c| c.starts_with(SYNTH_INSTRUCTION));
        let usage = self.synth_usage.clone();
        let fut = self.inner.complete(request, cancel);
        Box::pin(async move {
            let mut response = fut.await?;
            if is_synth {
                response.usage = Some(usage);
            }
            Ok(response)
        })
    }
}

fn scripted824_footer_client() -> SynthUsageClient824 {
    let tool_resp = ChatResponse {
        content: None,
        raw_message: None,
        tool_calls: vec![ToolCall {
            id: "c1".to_string(),
            name: "read_file".to_string(),
            arguments: r#"{"path":"src/main.rs"}"#.to_string(),
        }],
        usage: Some(full824_usage(90_000, 0, 0, 10_000, 0)),
        model: "fake-model".to_string(),
        finish_reason: Some("tool_calls".to_string()),
        http_attempts: 0,
        retry_sleep_ms: 0,
    };
    let mut final_resp = json824_response(FINDING824_JSON);
    final_resp.usage = Some(full824_usage(60_000, 1_000, 0, 0, 0));
    let mut verifier_resp = json824_response(
        r#"{"verdict":"confirmed","confidence":95,"rationale":"Confirmed by reread.","category_agrees":true}"#,
    );
    verifier_resp.usage = Some(full824_usage(10_000, 0, 0, 0, 0));
    SynthUsageClient824 {
        inner: FakeClient::laned(
            vec![tool_resp, final_resp],
            vec![],
            vec![],
            vec![verifier_resp],
        ),
        synth_usage: full824_usage(20_000, 0, 0, 0, 0),
    }
}

fn load824_footer_cfg(seed: &CachedPricing, base_url: &str) -> Config {
    let dir = tempdir("sticky824-cfg");
    let state_dir = dir.join("state");
    std::fs::create_dir_all(&state_dir).expect("state dir");
    store_pricing_cache(&state_dir, seed).expect("seed cache");
    let path = dir.join("config.yaml");
    let body = format!(
        "state_dir: \"{}\"\n\
         sandbox:\n  image: caduceus-worker@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\n\
         review:\n  usd_ceiling: 1.50\n",
        state_dir.display()
    );
    std::fs::write(&path, body).expect("write config");
    let env = RawEnv {
        caduceus_llm_base_url: Some(base_url.to_string()),
        caduceus_llm_model: Some("fake-model".to_string()),
        caduceus_llm_model_verifier: Some("fake-verifier".to_string()),
        ..Default::default()
    };
    Config::load_from_captured(&path, &env).expect("load 824 footer config")
}

#[tokio::test]
async fn footer_judged_usd_renders_from_fetched_only_meta() {
    let root = tempdir("sticky-fetched824");
    let h = harness824(&root).await;
    let prep = prep824(&h).await;
    let gateway = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"data": []})))
        .mount(&gateway)
        .await;
    let cache = CachedPricing {
        schema_version: PRICING_CACHE_SCHEMA_VERSION,
        fetched_at_unix: chrono::Utc::now().timestamp(),
        models: BTreeMap::from([
            (
                "fake-model".to_string(),
                footer824_card(300_000_000, 6_000_000, 1_200_000_000),
            ),
            (
                "fake-verifier".to_string(),
                footer824_card(600_000_000, 12_000_000, 2_400_000_000),
            ),
        ]),
    };
    // No `usd_rates` key anywhere: the cache seed is the only
    // possible rate source in this fixture.
    let cfg = load824_footer_cfg(&cache, &gateway.uri());
    let ar = cfg.review().expect("review block");
    for model in ["fake-model", "fake-verifier"] {
        assert!(
            matches!(
                ar.usd_rate_sources.get(model),
                Some(UsdRateSource::Fetched { .. })
            ),
            "{model} must resolve from the fetched cache"
        );
    }
    assert!(review_usd_rates(&cfg).is_some());

    let client = scripted824_footer_client();
    let (result, _capture) = run_engine(
        &client,
        &prep,
        &h.tools,
        &inputs824(&cfg, LoopBudgets::default()),
    )
    .await
    .expect("engine run");
    let meta = &result.meta;
    // Hand-computed: tool 90_000×3e8 + 10_000×1.2e9 = 39_000 µUSD;
    // final 60_000×3e8 + 1_000×6e6 = 18_006 µUSD; verifier
    // 10_000×6e8 = 6_000 µUSD; synth 20_000×3e8 = 6_000 µUSD.
    assert_eq!(meta.finder_usd_micro, Some(57_006));
    assert_eq!(meta.verifier_usd_micro, Some(6_000));
    assert_eq!(meta.synth_usd_micro, Some(6_000));
    assert_eq!(meta.usd_pooled_micro, 69_006);
    assert_eq!(meta.usd_ceiling_micro, 1_500_000);

    let review = pass_review(vec![]);
    let rendered = render_sticky_comment(&input(&review, Some(meta)));
    assert!(
        rendered.contains("| Stage | Model | Tokens | Cached | Tools | Cost USD |"),
        "usd column header:\n{rendered}"
    );
    let stage_row = |stage: &str| {
        rendered
            .lines()
            .find(|l| l.contains(&format!("| {stage} |")))
            .expect("stage row present")
            .to_string()
    };
    let finder_row = stage_row("Finder");
    assert!(
        finder_row.contains("`fake-model`") && finder_row.contains("$0.06"),
        "finder row carries the fetched-judged figure: {finder_row}"
    );
    let verifier_row = stage_row("Verifier");
    assert!(
        verifier_row.contains("$0.01"),
        "verifier row carries the fetched-judged figure: {verifier_row}"
    );
    let synth_row = stage_row("Synth");
    assert!(
        synth_row.contains("$0.01"),
        "synth row carries the fetched-judged figure: {synth_row}"
    );
    assert!(
        rendered.contains("Cost $0.07 / $1.50"),
        "provenance line:\n{rendered}"
    );

    // Contrast: the same meta with every USD stamp cleared
    // hides the column entirely (the tokens-only failure mode).
    let mut bare = meta.clone();
    bare.finder_usd_micro = None;
    bare.verifier_usd_micro = None;
    bare.synth_usd_micro = None;
    bare.usd_pooled_micro = 0;
    bare.usd_computed_micro = 0;
    bare.usd_upstream_micro = 0;
    bare.usd_estimated_micro = 0;
    bare.usd_ceiling_micro = 0;
    let rendered_bare = render_sticky_comment(&input(&review, Some(&bare)));
    assert!(
        !rendered_bare.contains("Cost USD") && !rendered_bare.contains("Cost $"),
        "no USD column without stamps:\n{rendered_bare}"
    );
}

#[tokio::test]
async fn footer_stage_tool_calls_populate_end_to_end_across_stages() {
    let root = tempdir("sticky-stage-tools");
    let h = harness824(&root).await;
    let prep = prep824(&h).await;

    let tool_resp = ChatResponse {
        content: None,
        raw_message: None,
        tool_calls: vec![ToolCall {
            id: "c1".to_string(),
            name: "read_file".to_string(),
            arguments: r#"{"path":"src/main.rs"}"#.to_string(),
        }],
        usage: Some(full824_usage(90_000, 0, 0, 10_000, 0)),
        model: "fake-model".to_string(),
        finish_reason: Some("tool_calls".to_string()),
        http_attempts: 0,
        retry_sleep_ms: 0,
    };
    let mut final_resp = json824_response(FINDING824_JSON);
    final_resp.usage = Some(full824_usage(60_000, 1_000, 0, 0, 0));
    let mut empty_with_usage = json824_response(r#"{"findings":[]}"#);
    empty_with_usage.usage = Some(full824_usage(1_000, 0, 0, 0, 0));
    let mut verifier_resp = json824_response(
        r#"{"verdict":"confirmed","confidence":95,"rationale":"Confirmed by reread.","category_agrees":true}"#,
    );
    verifier_resp.usage = Some(full824_usage(10_000, 0, 0, 0, 0));
    let client = SynthUsageClient824 {
        inner: FakeClient::laned_with_empty_finder(
            vec![tool_resp, final_resp],
            vec![],
            vec![],
            vec![verifier_resp],
            empty_with_usage,
        ),
        synth_usage: full824_usage(20_000, 0, 0, 0, 0),
    };

    let cfg = Config::test_defaults(&root);
    let (result, _capture) = run_engine(
        &client,
        &prep,
        &h.tools,
        &inputs824(&cfg, LoopBudgets::default()),
    )
    .await
    .expect("engine run");
    let meta = &result.meta;
    assert_eq!(meta.tool_calls, 1);
    assert_eq!(meta.finder_tool_calls, Some(1));
    assert_eq!(meta.verifier_tool_calls, Some(0));
    assert_eq!(meta.synth_tool_calls, Some(0));

    let review = result.review.as_ref().expect("review");
    let rendered = render_sticky_comment(&input(review, Some(meta)));
    assert!(
        rendered.contains("| Finder | `fake-model` | 163,000 | 1,000 | 1 |"),
        "finder row tool calls:\n{rendered}"
    );
    assert!(
        rendered.contains("| Verifier | `fake-model` | 10,000 | 0 | 0 |"),
        "verifier row tool calls:\n{rendered}"
    );
    assert!(
        rendered.contains("| Synth | — | 20,000 | 0 | 0 |"),
        "synth row tool calls:\n{rendered}"
    );
    assert!(
        rendered.contains("| **Total** | | **193,000** | **1,000** | **1** |"),
        "pooled total row:\n{rendered}"
    );
    assert!(
        rendered.contains("Engine `caduceus-engine-3` · 1 tool calls"),
        "provenance line untouched:\n{rendered}"
    );
}

fn coverage_meta(reviewable: usize, partial_reason: Option<&str>) -> CoverageMeta {
    CoverageMeta {
        reviewable,
        diffs_seen: reviewable.saturating_sub(usize::from(partial_reason.is_some())),
        unseen: usize::from(partial_reason.is_some()),
        deep_read_reviewable: 0,
        examined_paths: 0,
        partial_reason: partial_reason.map(str::to_string),
        unseen_paths: Vec::new(),
    }
}

fn heading_of(rendered: &str) -> &str {
    rendered
        .lines()
        .find(|line| line.starts_with("## "))
        .expect("verdict heading present")
}

#[test]
fn genuine_partial_pass_heading_names_partial_coverage() {
    let review = pass_review(vec![]);
    let mut m = gated_meta();
    m.coverage = Some(coverage_meta(3, Some("unexamined files remain")));
    let rendered = render_sticky_comment(&input(&review, Some(&m)));
    assert_eq!(
        heading_of(&rendered),
        "## ⚠️ Auto review: PASS (partial coverage)"
    );
    let again = render_sticky_comment(&input(&review, Some(&m)));
    assert_eq!(rendered, again, "tick-stable sticky render");
}

#[test]
fn legacy_partial_segment_aligns_pass_heading() {
    let review = Review {
        verdict: Verdict::Pass,
        summary: "mostly fine\n\n**Coverage:** 2 of 3 files examined (2 paths read) · **Lane stops:** none · **Verdict scope:** partial (unexamined files remain)".to_string(),
        findings: vec![],
    };
    let m = gated_meta();
    assert!(m.coverage.is_none());
    let rendered = render_sticky_comment(&input(&review, Some(&m)));
    assert_eq!(
        heading_of(&rendered),
        "## ⚠️ Auto review: PASS (partial coverage)"
    );
}

#[test]
fn scope_zero_pass_heading_is_skipped() {
    let review = Review {
        verdict: Verdict::Pass,
        summary: "nothing to review\n\n**Coverage:** 0 of 0 diffs reviewed (0 changed files read via tools, 0 paths read) · **Lane stops:** none · **Verdict scope:** skipped (no reviewable files)".to_string(),
        findings: vec![],
    };
    let mut m = gated_meta();
    m.coverage = Some(coverage_meta(0, None));
    let rendered = render_sticky_comment(&input(&review, Some(&m)));
    assert_eq!(heading_of(&rendered), "## ⏭️ Auto review: SKIPPED");

    let historical = Review {
        verdict: Verdict::Pass,
        summary: "nothing to review\n\n**Coverage:** 0 of 0 files examined (0 paths read) · **Lane stops:** finder no finder lane ran · **Verdict scope:** partial (no finder lane ran)".to_string(),
        findings: vec![],
    };
    let historical_meta = gated_meta();
    let rendered = render_sticky_comment(&input(&historical, Some(&historical_meta)));
    assert_eq!(heading_of(&rendered), "## ⏭️ Auto review: SKIPPED");
}

#[test]
fn clean_complete_pass_keeps_plain_pass_heading() {
    let review = pass_review(vec![]);
    let mut m = gated_meta();
    m.coverage = Some(coverage_meta(3, None));
    let rendered = render_sticky_comment(&input(&review, Some(&m)));
    assert_eq!(heading_of(&rendered), "## ✅ Auto review: PASS");
}

#[test]
fn degraded_pass_keeps_pass_heading_and_incomplete_alert() {
    let review = pass_review(vec![]);
    let mut m = gated_meta();
    m.degraded_reason = Some("loop exhausted".to_string());
    m.coverage = Some(coverage_meta(3, Some("unexamined files remain")));
    let rendered = render_sticky_comment(&input(&review, Some(&m)));
    assert_eq!(heading_of(&rendered), "## ✅ Auto review: PASS");
    assert!(
        rendered.contains("> [!WARNING]\n> **Incomplete review:** loop exhausted"),
        "degraded alert:\n{rendered}"
    );
}

#[test]
fn provisional_pass_keeps_plain_heading_and_suffix() {
    let review = pass_review(vec![]);
    let m = meta(); // gate_ran=false → provisional
    let rendered = render_sticky_comment(&input(&review, Some(&m)));
    assert_eq!(
        heading_of(&rendered),
        "## ✅ Auto review: PASS · provisional: no verifier yet"
    );
}

#[test]
fn partial_with_blocking_finding_keeps_fail_heading() {
    let review = fail_review(vec![finding("hardcoded secret", Severity::Blocking)]);
    let mut m = gated_meta();
    m.coverage = Some(coverage_meta(3, Some("unexamined files remain")));
    let rendered = render_sticky_comment(&input(&review, Some(&m)));
    assert_eq!(
        heading_of(&rendered),
        "## ❌ Auto review: FAIL — **1 blocking**"
    );
}
