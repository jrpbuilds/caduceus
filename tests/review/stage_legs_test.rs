//! #682 per-stage leg aggregation pins: pooling per stage,
//! subset-total normalization, synth absence, USD micro
//! gating, and the #811 cached-read fold at the
//! `synth::stage_legs` seam the engine meta build feeds.

use caduceus::review::engine::synth::stage_legs;
use caduceus::review::TokenUsage;

fn usage(prompt: Option<u64>, completion: Option<u64>, total: Option<u64>) -> Option<TokenUsage> {
    Some(TokenUsage {
        prompt_tokens: prompt,
        completion_tokens: completion,
        total_tokens: total,
        ..Default::default()
    })
}

#[test]
fn stage_legs_pools_finder_and_verifier_responses() {
    let finder = vec![
        usage(Some(60), Some(40), Some(100)),
        None,
        usage(Some(10), Some(5), Some(15)),
    ];
    let verifier = vec![usage(Some(7), Some(3), Some(10))];
    let synth_one = usage(Some(1), Some(1), Some(2));
    let legs = stage_legs(
        &finder,
        &verifier,
        synth_one.as_ref(),
        250_000,
        0,
        1_000_000,
    );
    let finder_usage = legs.finder_usage.expect("finder leg present");
    assert_eq!(finder_usage.total_tokens, Some(115));
    assert_eq!(finder_usage.prompt_tokens, Some(70));
    assert_eq!(finder_usage.completion_tokens, Some(45));
    let verifier_usage = legs.verifier_usage.expect("verifier leg present");
    assert_eq!(verifier_usage.total_tokens, Some(10));
    let synth_usage = legs.synth_usage.expect("synth leg present");
    assert_eq!(synth_usage.total_tokens, Some(2));
    assert_eq!(legs.finder_usd_micro, Some(250_000));
    assert_eq!(legs.verifier_usd_micro, None, "zero micro stays absent");
    assert_eq!(legs.synth_usd_micro, Some(1_000_000));
    // Finder carried a blind `None` response, so its tool-call
    // count stays absent rather than undercounting; verifier and
    // synth had complete usage coverage with zero tool calls.
    assert_eq!(legs.finder_tool_calls, None);
    assert_eq!(legs.verifier_tool_calls, Some(0));
    assert_eq!(legs.synth_tool_calls, Some(0));
}

#[test]
fn stage_legs_drops_subset_total_keeps_parts() {
    // One response reports total; the other reports only
    // prompt/completion. The aggregate total (100) undercounts
    // the parts (70/45 = 115), so the leg drops the total and
    // the footer renders the fuller parts (gen-1 warning).
    let verifier = vec![
        usage(Some(60), Some(40), Some(100)),
        usage(Some(10), Some(5), None),
    ];
    let legs = stage_legs(&[], &verifier, None, 0, 5_000, 0);
    let verifier_usage = legs.verifier_usage.expect("verifier leg present");
    assert_eq!(verifier_usage.total_tokens, None);
    assert_eq!(verifier_usage.prompt_tokens, Some(70));
    assert_eq!(verifier_usage.completion_tokens, Some(45));
    assert_eq!(legs.verifier_usd_micro, Some(5_000));
}

#[test]
fn stage_legs_drops_disjoint_total_keeps_parts() {
    // Gen-2 warning: a total-only response disjoint from a
    // parts-only response. Every per-field count is 1, but
    // only one of the two reporting calls reported a total,
    // so the aggregate total (10) undercounts the parts
    // (10/5 = 15) and must drop in favour of the parts.
    let finder = vec![usage(None, None, Some(10)), usage(Some(10), Some(5), None)];
    let legs = stage_legs(&finder, &[], None, 0, 0, 0);
    let finder_usage = legs.finder_usage.expect("finder leg present");
    assert_eq!(finder_usage.total_tokens, None);
    assert_eq!(finder_usage.prompt_tokens, Some(10));
    assert_eq!(finder_usage.completion_tokens, Some(5));
}

#[test]
fn stage_legs_keeps_blind_gateway_total() {
    // Total-only responses (no prompt/completion anywhere):
    // the total is the only figure and is kept.
    let finder = vec![usage(None, None, Some(50)), usage(None, None, Some(25))];
    let legs = stage_legs(&finder, &[], None, 0, 0, 0);
    let finder_usage = legs.finder_usage.expect("finder leg present");
    assert_eq!(finder_usage.total_tokens, Some(75));
    assert_eq!(finder_usage.prompt_tokens, None);
}

#[test]
fn stage_legs_synth_absent_and_micro_gating() {
    // Synth absent (guarded out by the caller) stays absent
    // even when no micro is passed; a present synth usage
    // with zero judged micro keeps tokens, drops USD.
    let legs = stage_legs(&[], &[], None, 0, 0, 0);
    assert!(legs.synth_usage.is_none());
    assert_eq!(legs.synth_usd_micro, None);
    assert!(legs.finder_usage.is_none());
    assert!(legs.verifier_usage.is_none());

    let synth_one = usage(Some(3), Some(2), Some(5));
    let legs = stage_legs(&[], &[], synth_one.as_ref(), 0, 0, 0);
    let synth_usage = legs.synth_usage.expect("synth leg present");
    assert_eq!(synth_usage.total_tokens, Some(5));
    assert_eq!(legs.synth_usd_micro, None, "zero micro stays absent");
}

fn usage_cached(
    prompt: Option<u64>,
    completion: Option<u64>,
    total: Option<u64>,
    cache_read: Option<u64>,
) -> Option<TokenUsage> {
    Some(TokenUsage {
        prompt_tokens: prompt,
        completion_tokens: completion,
        total_tokens: total,
        cache_read,
        ..Default::default()
    })
}

#[test]
fn stage_legs_folds_cached_reads_per_stage() {
    // #811: cached reads fold per stage from the captured
    // responses into the leg (the shared pooled aggregate
    // resets `cache_read`; stage legs carry it for the
    // footer Cached column). Per-field sums over reporters:
    // a stage with no cache-reporting response stays None.
    let finder = vec![
        usage_cached(Some(60), Some(40), Some(100), Some(900)),
        None,
        usage_cached(Some(10), Some(5), Some(15), Some(100)),
    ];
    let verifier = vec![usage_cached(Some(7), Some(3), Some(10), None)];
    let legs = stage_legs(&finder, &verifier, None, 0, 0, 0);
    let finder_usage = legs.finder_usage.expect("finder leg present");
    assert_eq!(finder_usage.cache_read, Some(1_000));
    let verifier_usage = legs.verifier_usage.expect("verifier leg present");
    assert_eq!(verifier_usage.cache_read, None, "no reporter stays absent");
}

fn usage_tools(
    prompt: Option<u64>,
    completion: Option<u64>,
    total: Option<u64>,
    tool_calls: u32,
) -> Option<TokenUsage> {
    Some(TokenUsage {
        prompt_tokens: prompt,
        completion_tokens: completion,
        total_tokens: total,
        tool_calls,
        ..Default::default()
    })
}

#[test]
fn stage_legs_pools_tool_calls_per_stage() {
    let finder = vec![
        usage_tools(Some(60), Some(40), Some(100), 3),
        usage_tools(Some(10), Some(5), Some(15), 2),
        usage_tools(Some(5), Some(5), Some(10), 0),
    ];
    let verifier = vec![
        usage_tools(Some(7), Some(3), Some(10), 0),
        usage_tools(Some(4), Some(2), Some(6), 1),
    ];
    let synth_one = usage_tools(Some(1), Some(1), Some(2), 0);
    let legs = stage_legs(&finder, &verifier, synth_one.as_ref(), 0, 0, 0);
    assert_eq!(legs.finder_tool_calls, Some(5));
    assert_eq!(legs.verifier_tool_calls, Some(1));
    assert_eq!(legs.synth_tool_calls, Some(0));
}

#[test]
fn stage_legs_tool_calls_absent_and_mixed_reporting() {
    // Absent stages yield None (never zero).
    let absent = stage_legs(&[], &[], None, 0, 0, 0);
    assert_eq!(absent.finder_tool_calls, None);
    assert_eq!(absent.verifier_tool_calls, None);
    assert_eq!(absent.synth_tool_calls, None);

    // All-blind responses yield None.
    let all_blind = stage_legs(&[None, None], &[None], None, 0, 0, 0);
    assert_eq!(all_blind.finder_tool_calls, None);
    assert_eq!(all_blind.verifier_tool_calls, None);

    // Mixed reporting (some Some, some None) drops the stage
    // tool-call count rather than rendering a subset sum that
    // could undercount blind responses.
    let mixed_finder = vec![
        usage_tools(Some(60), Some(40), Some(100), 4),
        None,
        usage_tools(Some(10), Some(5), Some(15), 2),
    ];
    let mixed_verifier = vec![None, usage_tools(Some(7), Some(3), Some(10), 1)];
    let mixed = stage_legs(&mixed_finder, &mixed_verifier, None, 0, 0, 0);
    assert_eq!(mixed.finder_tool_calls, None);
    assert_eq!(mixed.verifier_tool_calls, None);
}

#[test]
fn stage_legs_disjoint_token_reporting_keeps_complete_tool_calls() {
    // Both responses carried a usage row (no blind responses):
    // subset total_tokens drops as usual, while per-response
    // tool_calls are complete across both calls and sum cleanly.
    let finder = vec![
        usage_tools(None, None, Some(10), 2),
        usage_tools(Some(10), Some(5), None, 3),
    ];
    let legs = stage_legs(&finder, &[], None, 0, 0, 0);
    let finder_usage = legs.finder_usage.expect("finder leg present");
    assert_eq!(finder_usage.total_tokens, None);
    assert_eq!(finder_usage.prompt_tokens, Some(10));
    assert_eq!(finder_usage.completion_tokens, Some(5));
    assert_eq!(legs.finder_tool_calls, Some(5));
    assert_eq!(legs.verifier_tool_calls, None);
    assert_eq!(legs.synth_tool_calls, None);
}
