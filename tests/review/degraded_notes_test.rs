//! Degraded-note render pins: one degraded sentence, shown
//! once per public surface. The v3 sticky renders the
//! degraded note in the header alert AND carries the same
//! note as the summary's leading paragraph — the renderer
//! must not repeat it. A v3 render with no wire note keeps
//! the summary paragraph intact, so persisted summaries
//! never lose their wording on surfaces without the alert.

use caduceus::config::PublicationMode;
use caduceus::review::engine::dedupe_lane_notes;
use caduceus::review::engine::prep::{ChangedFile, PrepBundle};
use caduceus::review::engine::synth::{build_summary, CoverageReport};
use caduceus::review::sticky_comment::{render_sticky_comment, RenderInput};
use caduceus::review::{RepositoryId, Review, ReviewTarget, RunMeta, TokenUsage, Verdict};
use std::collections::HashSet;

const SHA: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const NOTE: &str = "shared review token pool drained; findings emitted in a final pass";
const HUMANIZED: &str =
    "hit the token budget before finishing; results only cover the files checked so far.";

fn meta(degraded_reason: Option<String>) -> RunMeta {
    RunMeta {
        engine_version: "caduceus-engine-1".to_string(),
        finder_model: Some("test-model".to_string()),
        verifier_model: None,
        synth_model: None,
        usage: Some(TokenUsage {
            prompt_tokens: Some(100),
            completion_tokens: Some(50),
            total_tokens: Some(150),
            ..Default::default()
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

fn review_v3(summary: &str) -> Review {
    Review {
        verdict: Verdict::Pass,
        summary: summary.to_string(),
        findings: Vec::new(),
    }
}

fn input_v3<'a>(review: &'a Review, meta: Option<&'a RunMeta>) -> RenderInput<'a> {
    RenderInput {
        review,
        meta,
        reviewed_head_sha: SHA,
        current_head_sha: None,
        review_generation: 1,
        publication_mode: PublicationMode::Update,
        repo_full_name: None,
        show_spend: false,
        min_display_confidence: None,
        is_fork: false,
        rerun_command: None,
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
    let body = render_sticky_comment(&input_v3(&review, Some(&m)));
    assert_eq!(
        body.matches(NOTE).count(),
        0,
        "wire note never renders raw beside the alert:\n{body}"
    );
    assert_eq!(
        body.matches(HUMANIZED).count(),
        1,
        "humanized degraded sentence renders exactly once:\n{body}"
    );
    assert!(
        body.contains(&format!(
            "> [!WARNING]\n> **Incomplete review:** {HUMANIZED}"
        )),
        "the one rendering is the header alert:\n{body}"
    );
    assert!(
        body.contains("0 findings"),
        "subtitle carries finding count:\n{body}"
    );
    assert!(
        body.contains(
            "No blocking issues, warnings, or suggestions found before the review reached its limit."
        ),
        "degraded default prose:\n{body}"
    );
    assert!(
        body.contains("## ⚠️ Auto review: Incomplete"),
        "degraded heading:\n{body}"
    );
    assert!(
        !body.contains("**0 blocking · 0 warnings · 0 suggestions**"),
        "raw counts wall stripped from prose:\n{body}"
    );
}

#[test]
fn v3_sticky_renders_callout_once_when_summary_lacks_the_prefix() {
    let review = review_v3("plain summary text");
    let m = meta(Some(NOTE.to_string()));
    let body = render_sticky_comment(&input_v3(&review, Some(&m)));
    assert_eq!(
        body.matches(HUMANIZED).count(),
        1,
        "callout is the only rendering:\n{body}"
    );
    assert_eq!(
        body.matches(NOTE).count(),
        0,
        "wire note not repeated:\n{body}"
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
    let body = render_sticky_comment(&input_v3(&review, Some(&m)));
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
    let body = render_sticky_comment(&input_v3(&review, Some(&m)));
    assert_eq!(
        body.matches(NOTE).count(),
        0,
        "every summary copy drops; only the alert renders:\n{body}"
    );
    assert_eq!(
        body.matches(HUMANIZED).count(),
        1,
        "humanized alert renders once:\n{body}"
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
fn v3_sticky_strips_real_build_summary_paragraph() {
    // End-to-end lockstep: the paragraph synth actually
    // emits (not a hand-written copy) is the one the v3
    // strip removes beside the alert.
    let prep = PrepBundle {
        schema_version: 3,
        target: ReviewTarget {
            repository: RepositoryId {
                owner: "o".to_string(),
                repo: "r".to_string(),
            },
            pull_request: 7,
            head_sha: "a".repeat(40),
            base_sha: "b".repeat(40),
            base_ref: "main".to_string(),
            merge_base: "b".repeat(40),
        },
        pr_title: String::new(),
        pr_body: String::new(),
        discussion: String::new(),
        changed_files: vec![ChangedFile {
            path: "src/main.rs".to_string(),
            orig_path: None,
            status: 'M',
            diff: String::new(),
            added_lines: Vec::new(),
        }],
        skipped_files: Vec::new(),
        prior_findings: Vec::new(),
    };
    let examined: HashSet<String> = ["src/main.rs".to_string()].into_iter().collect();
    let coverage = CoverageReport::new(
        &prep,
        &std::collections::HashSet::new(),
        &examined,
        &[],
        false,
        3,
        false,
        1,
    );
    let summary = build_summary(&prep, &[], &[], Some(NOTE), false, 0, &coverage);
    assert!(
        summary.starts_with(&format!("**Incomplete review:** {NOTE}")),
        "synth summary leads with the degraded paragraph:\n{summary}"
    );
    let review = review_v3(&summary);
    let m = meta(Some(NOTE.to_string()));
    let body = render_sticky_comment(&input_v3(&review, Some(&m)));
    assert_eq!(
        body.matches(NOTE).count(),
        0,
        "real synth paragraph stripped beside the alert:\n{body}"
    );
    assert_eq!(
        body.matches(HUMANIZED).count(),
        1,
        "humanized alert renders once:\n{body}"
    );
    assert!(
        body.contains("0 findings"),
        "subtitle carries finding count:\n{body}"
    );
    assert!(
        body.contains(
            "No blocking issues, warnings, or suggestions found before the review reached its limit."
        ),
        "degraded default prose:\n{body}"
    );
    assert!(
        body.contains("## ⚠️ Auto review: Incomplete"),
        "degraded heading:\n{body}"
    );
    assert!(
        !body.contains("**0 blocking · 0 warnings · 0 suggestions**"),
        "raw counts wall stripped from prose:\n{body}"
    );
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
fn warning_banner_humanizes_known_degraded_notes_and_strips_wire_copy() {
    for (note, humanized) in [
        (
            "context window prompt limit reached; findings emitted in a final pass",
            "hit the model's context limit before finishing; \
             results only cover the files checked so far.",
        ),
        (
            "context window prompt limit reached (2 lanes); findings emitted in a final pass",
            "hit the model's context limit before finishing (2 checks); \
             results only cover the files checked so far.",
        ),
        (
            "wall-clock deadline reached",
            "hit the time limit before finishing; results only cover the files checked so far.",
        ),
        (
            "USD budget exhausted",
            "hit the spend limit before finishing; results only cover the files checked so far.",
        ),
        (
            "context window prompt limit reached (1 lanes); findings emitted in a final pass",
            "hit the model's context limit before finishing (1 check); \
             results only cover the files checked so far.",
        ),
        (
            "round budget exhausted",
            "hit the step limit before finishing; results only cover the files checked so far.",
        ),
        (
            "tool-call budget exhausted",
            "hit the tool-call limit before finishing; \
             results only cover the files checked so far.",
        ),
        (
            "tool-byte budget exhausted; findings emitted in a final pass",
            "hit the file-reading limit before finishing; \
             results only cover the files checked so far.",
        ),
        (
            "no new evidence across consecutive rounds",
            "stopped early after no new findings emerged; \
             results only cover the files checked so far.",
        ),
    ] {
        let summary = format!("**Incomplete review:** {note}\n\nplain summary text");
        let review = review_v3(&summary);
        let m = meta(Some(note.to_string()));
        let body = render_sticky_comment(&input_v3(&review, Some(&m)));
        assert!(
            body.contains(&format!(
                "> [!WARNING]\n> **Incomplete review:** {humanized}"
            )),
            "humanized banner for {note:?}:\n{body}"
        );
        assert_eq!(
            body.matches(note).count(),
            0,
            "wire note stripped for {note:?}:\n{body}"
        );
        assert_eq!(
            body.matches("**Incomplete review:**").count(),
            1,
            "alert is the only incomplete lead for {note:?}:\n{body}"
        );
        assert!(!body.contains('\u{2014}'), "no em-dashes:\n{body}");
    }
}

#[test]
fn warning_banner_preserves_custom_degraded_notes_verbatim() {
    for (note, rendered) in [
        (
            "verifier gate incomplete: token_ceiling_pre_gate",
            "verifier gate incomplete: token_ceiling_pre_gate",
        ),
        (
            "USD pricing unavailable: some responses had no resolvable price",
            "USD pricing unavailable: some responses had no resolvable price",
        ),
        ("custom stop \u{2014} details", "custom stop - details"),
        (
            "context window prompt limit reached (foo lanes); findings emitted in a final pass",
            "context window prompt limit reached (foo lanes); findings emitted in a final pass",
        ),
    ] {
        let summary = format!("**Incomplete review:** {note}\n\nplain summary text");
        let review = review_v3(&summary);
        let m = meta(Some(note.to_string()));
        let body = render_sticky_comment(&input_v3(&review, Some(&m)));
        assert!(
            body.contains(&format!(
                "> [!WARNING]\n> **Incomplete review:** {rendered}"
            )),
            "verbatim banner for {note:?}:\n{body}"
        );
        assert_eq!(
            body.matches("**Incomplete review:**").count(),
            1,
            "alert is the only incomplete lead:\n{body}"
        );
        assert!(!body.contains('\u{2014}'), "no em-dashes:\n{body}");
    }
}
