//! Degraded-note render pins: one degraded sentence, shown
//! once per public surface. The v3 sticky renders the
//! degraded note in the header alert AND carries the same
//! note as the summary's leading paragraph — the renderer
//! must not repeat it. The v1 renderer (summary only) and a
//! v3 render with no wire note keep the summary paragraph
//! intact, so persisted summaries never lose their wording
//! on surfaces without the alert.

use caduceus::config::PublicationMode;
use caduceus::review::engine::dedupe_lane_notes;
use caduceus::review::sticky_comment::{
    render_sticky_comment, render_sticky_comment_v3, RenderInput, RenderInputV3,
};
use caduceus::review::{Review, ReviewV3, RunMetaV3, TokenUsage, Verdict};

const SHA: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const NOTE: &str = "shared review token pool drained; findings emitted in a final pass";

fn meta(degraded_reason: Option<String>) -> RunMetaV3 {
    RunMetaV3 {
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
        }),
        tool_calls: 3,
        started_at: None,
        finished_at: None,
        migrated_from_schema_version: None,
        rubric_version: None,
        gate_ran: true,
        lane_failures: Vec::new(),
        degraded_reason,
        usage_calls_total: 0,
        usage_prompt_n: 0,
        usage_completion_n: 0,
        usage_total_n: 0,
        usd_ceiling_micro: 0,
        usd_pooled_micro: 0,
        usd_upstream_micro: 0,
        usd_computed_micro: 0,
        usd_estimated_micro: 0,
        billed_equiv_tokens: None,
        billed_equiv_incomplete_n: 0,
    }
}

fn review_v3(summary: &str) -> ReviewV3 {
    ReviewV3 {
        verdict: Verdict::Pass,
        summary: summary.to_string(),
        findings: Vec::new(),
    }
}

fn input_v3<'a>(review: &'a ReviewV3, meta: Option<&'a RunMetaV3>) -> RenderInputV3<'a> {
    RenderInputV3 {
        review,
        meta,
        reviewed_head_sha: SHA,
        current_head_sha: None,
        review_generation: 1,
        publication_mode: PublicationMode::Update,
        repo_full_name: None,
        show_spend: false,
    }
}

#[test]
fn v3_sticky_renders_degraded_note_once_when_summary_repeats_it() {
    let summary = format!(
        "**Incomplete review:** {NOTE}\n\n\
         **0 blocking · 0 warnings · 0 suggestions** across 1 changed file; 0 skipped."
    );
    let review = review_v3(&summary);
    let m = meta(Some(NOTE.to_string()));
    let body = render_sticky_comment_v3(&input_v3(&review, Some(&m)));
    assert_eq!(
        body.matches(NOTE).count(),
        1,
        "degraded sentence renders exactly once:\n{body}"
    );
    assert!(
        body.contains(&format!("> [!WARNING]\n> **Incomplete review:** {NOTE}")),
        "the one rendering is the header alert:\n{body}"
    );
    assert!(
        body.contains("**0 blocking · 0 warnings · 0 suggestions**"),
        "summary counts survive the strip:\n{body}"
    );
}

#[test]
fn v3_sticky_renders_callout_once_when_summary_lacks_the_prefix() {
    let review = review_v3("plain summary text");
    let m = meta(Some(NOTE.to_string()));
    let body = render_sticky_comment_v3(&input_v3(&review, Some(&m)));
    assert_eq!(
        body.matches(NOTE).count(),
        1,
        "callout is the only rendering:\n{body}"
    );
    assert!(
        body.contains("plain summary text"),
        "summary text untouched:\n{body}"
    );
}

#[test]
fn v3_sticky_keeps_summary_prefix_when_no_wire_note() {
    let summary = format!("**Incomplete review:** {NOTE}\n\nsummary tail");
    let review = review_v3(&summary);
    let m = meta(None);
    let body = render_sticky_comment_v3(&input_v3(&review, Some(&m)));
    assert_eq!(
        body.matches(NOTE).count(),
        1,
        "summary paragraph retained exactly once:\n{body}"
    );
    assert!(
        !body.contains("[!WARNING]"),
        "no alert without a wire note:\n{body}"
    );
}

#[test]
fn v3_sticky_drops_degraded_paragraph_everywhere_in_summary() {
    let summary = format!(
        "**Incomplete review:** {NOTE}\n\n\
         middle text\n\n\
         **Incomplete review:** {NOTE}\n\n\
         tail text"
    );
    let review = review_v3(&summary);
    let m = meta(Some(NOTE.to_string()));
    let body = render_sticky_comment_v3(&input_v3(&review, Some(&m)));
    assert_eq!(
        body.matches(NOTE).count(),
        1,
        "every summary copy drops; only the alert renders:\n{body}"
    );
    assert_eq!(
        body.matches("**Incomplete review:**").count(),
        1,
        "no summary paragraph survives beside the alert:\n{body}"
    );
    assert!(body.contains("middle text"), "body text survives:\n{body}");
    assert!(body.contains("tail text"), "tail text survives:\n{body}");
}

#[test]
fn dedupe_counts_bare_notes_without_consequence_tail() {
    let notes = vec![
        "wall-clock deadline reached".to_string(),
        "wall-clock deadline reached".to_string(),
    ];
    assert_eq!(
        dedupe_lane_notes(notes),
        vec!["wall-clock deadline reached (2 lanes)".to_string()],
        "no-'; ' repeat renders the count suffix at the end"
    );
    let single = vec!["wall-clock deadline reached".to_string()];
    assert_eq!(
        dedupe_lane_notes(single),
        vec!["wall-clock deadline reached".to_string()],
        "a lone bare note is byte-identical"
    );
}

#[test]
fn dedupe_interleaved_repeats_keep_first_seen_order() {
    let notes = vec![
        "token budget exhausted; findings emitted in a final pass".to_string(),
        "shared review token pool drained; findings emitted in a final pass".to_string(),
        "token budget exhausted; findings emitted in a final pass".to_string(),
    ];
    assert_eq!(
        dedupe_lane_notes(notes),
        vec![
            "token budget exhausted (2 lanes); findings emitted in a final pass".to_string(),
            "shared review token pool drained; findings emitted in a final pass".to_string(),
        ],
        "A-B-A collapses to A(2), B in first-seen order"
    );
}

#[test]
fn v1_sticky_renders_summary_prefix_once() {
    let review = Review {
        verdict: Verdict::Pass,
        summary: format!("**Incomplete review:** {NOTE}\n\nsummary tail"),
        findings: Vec::new(),
    };
    let input = RenderInput {
        review: &review,
        reviewed_head_sha: SHA,
        current_head_sha: None,
        review_generation: 1,
        publication_mode: PublicationMode::Update,
    };
    let body = render_sticky_comment(&input);
    assert_eq!(
        body.matches(NOTE).count(),
        1,
        "v1 summary renders the note once:\n{body}"
    );
    assert!(
        !body.contains("[!WARNING]"),
        "v1 has no alert callout:\n{body}"
    );
}
