//! Slice B leg-weight enforcement pins (#739): counting
//! ladder, stage factors and conversions, weights resolution,
//! reporting-stage identity (zero behaviour change pre-flip),
//! S1 pool geometry, and the #811 compact tokens line (face
//! Input/Output sums + stamped cached reads).

use caduceus::config::PublicationMode;
use caduceus::infra::config::{BudgetPreset, ExpertLimits, UsdRates};
use caduceus::review::engine::r#loop::{
    convert_leg_weighted, leg_stage_factor_milli, leg_weight_factor_milli, pool_cap_tokens,
    weighted_countable_tokens, LegWeightStage, LegWeights, LoopBudgets, LEG_WEIGHT_STAGE,
    VERIFIER_MINIMUM_TOKENS,
};
use caduceus::review::engine::usd::{
    billed_equivalent_tokens, resolve_leg_weights, UsdAccumulator,
};
use caduceus::review::sticky_comment::{render_sticky_comment_v3, RenderInputV3};
use caduceus::review::{
    validate_review_result_v3, ExecutionStatus, ReviewResultV3, ReviewV3, RunMetaV3, TokenUsage,
    Verdict, REVIEW_SCHEMA_VERSION_V3,
};
use std::collections::BTreeMap;

#[allow(clippy::too_many_arguments)]
fn usage(
    prompt: Option<u64>,
    completion: Option<u64>,
    total: Option<u64>,
    uncached: Option<u64>,
    read: Option<u64>,
    write: Option<u64>,
    output_visible: Option<u64>,
    reasoning: Option<u64>,
) -> TokenUsage {
    TokenUsage {
        prompt_tokens: prompt,
        completion_tokens: completion,
        total_tokens: total,
        input_uncached: uncached,
        cache_read: read,
        cache_write: write,
        output_visible,
        reasoning,
        reported_charged_micro_usd: None,
        upstream_micro_usd: None,
        is_byok: None,
        legs_complete: false,
        ..Default::default()
    }
}

/// Reconciled S1-shape response: prompt 10k = 1k uncached +
/// 8k read + 1k write; completions 500 visible + 200 reasoning.
fn reconciled() -> TokenUsage {
    usage(
        Some(10_000),
        Some(700),
        Some(10_700),
        Some(1_000),
        Some(8_000),
        Some(1_000),
        Some(500),
        Some(200),
    )
}

#[test]
fn legweight_stage_defaults_to_reporting_no_flip() {
    // The enforcement flip is Tier-R/paired-replay gated: it
    // must be a deliberate const change here (plus pin updates
    // across this file), never a silent default.
    assert_eq!(LEG_WEIGHT_STAGE, LegWeightStage::Reporting);
    assert_eq!(LEG_WEIGHT_STAGE.stamp(), "reporting");
    assert_eq!(leg_stage_factor_milli(), 1_000_000);
    assert_eq!(
        resolve_leg_weights(None, "f", "v", LEG_WEIGHT_STAGE),
        LegWeights::FACE
    );
}

#[test]
fn legweight_reporting_identity_is_face_value() {
    // Face weights reproduce the pre-Slice-B totals exactly:
    // total-preferred, else prompt+completion, blind = 0.
    let cases = [
        (reconciled(), 10_700),
        (
            usage(Some(300), Some(50), None, None, None, None, None, None),
            350,
        ),
        (usage(None, None, None, None, None, None, None, None), 0),
        (
            usage(None, Some(80), None, None, None, None, None, None),
            80,
        ),
    ];
    for (u, expected) in cases {
        assert_eq!(weighted_countable_tokens(&u, 1000, 1000), expected);
    }
}

#[test]
fn legweight_ladder_reconciled_partial_and_blind_rungs() {
    // Rung 1 (reconciled legs, S1 finder weights 500/1000):
    // 1000*1000 + 8000*500 + 1000*1000 + (500+200)*1000
    // = 6_700_000 milli -> 6700.
    assert_eq!(weighted_countable_tokens(&reconciled(), 500, 1000), 6_700);
    // Rung 2 (read present, uncached/write unreported): the
    // unattributed prompt portion (10000-8000) counts at full
    // weight: 2000*1000 + 8000*500 + 500*1000 = 6_500_000.
    let partial = usage(
        Some(10_000),
        Some(700),
        Some(10_700),
        None,
        Some(8_000),
        None,
        Some(500),
        None,
    );
    assert_eq!(weighted_countable_tokens(&partial, 500, 1000), 6_500);
    // Rung 3 (no read leg): reported total at face value.
    let no_read = usage(
        Some(4_000),
        Some(200),
        Some(4_200),
        Some(4_000),
        None,
        None,
        None,
        None,
    );
    assert_eq!(weighted_countable_tokens(&no_read, 500, 1000), 4_200);
    // Blind gateway: nothing reported counts zero.
    let blind = usage(None, None, None, None, None, None, None, None);
    assert_eq!(weighted_countable_tokens(&blind, 500, 1000), 0);
    // Haiku-class write premium flows through rung 1:
    // write leg at 1250 milli instead of 1000 -> +250.
    assert_eq!(weighted_countable_tokens(&reconciled(), 100, 1250), 3_750);
    // Prompt absent but every leg reported (gen-1 #750): the
    // legs reconcile without a prompt total — 1000 uncached +
    // 8000 read at 500 milli + 1000 write = 6_000_000 milli.
    let prompt_absent = usage(
        None,
        Some(0),
        None,
        Some(1_000),
        Some(8_000),
        Some(1_000),
        Some(0),
        None,
    );
    assert_eq!(weighted_countable_tokens(&prompt_absent, 500, 1000), 6_000);
    // Prompt absent, write unreported: rung 2 reconstructs the
    // prompt from the reported legs (1000 + 8000) before
    // subtracting the read: 1000*1000 + 8000*500 = 5_000_000.
    let prompt_absent_partial = usage(
        None,
        Some(0),
        None,
        Some(1_000),
        Some(8_000),
        None,
        Some(0),
        None,
    );
    assert_eq!(
        weighted_countable_tokens(&prompt_absent_partial, 500, 1000),
        5_000
    );
}

#[test]
fn legweight_factors_and_conversions() {
    // f(k) per-million at h_ref=0.841: (1-h) + h*k.
    assert_eq!(leg_weight_factor_milli(1000), 1_000_000);
    assert_eq!(leg_weight_factor_milli(500), 579_500);
    assert_eq!(leg_weight_factor_milli(250), 369_250);
    assert_eq!(leg_weight_factor_milli(20), 175_820);
    // Ceilings: 6M -> 3,477,000; frugal 3M -> 1,738,500 (S1).
    assert_eq!(convert_leg_weighted(6_000_000, 579_500), 3_477_000);
    assert_eq!(convert_leg_weighted(3_000_000, 579_500), 1_738_500);
    // B2 wall 4.0M -> 2,318,000; verifier carve 100k -> 57,950.
    assert_eq!(convert_leg_weighted(4_000_000, 579_500), 2_318_000);
    assert_eq!(
        convert_leg_weighted(VERIFIER_MINIMUM_TOKENS, 579_500),
        57_950
    );
    // Truncation, never rounds up into phantom headroom.
    assert_eq!(convert_leg_weighted(1, 579_500), 0);
}

#[test]
fn legweight_bucketed_walls_identity_at_reporting() {
    // bucketed() walls are face-value (run_engine converts
    // once at the resolved factor; identity while reporting):
    // recommended and frugal walls unchanged.
    let recommended =
        LoopBudgets::bucketed(5, 160, BudgetPreset::Recommended, &ExpertLimits::default());
    assert_eq!(recommended.max_tokens, 2_200_000);
    let frugal = LoopBudgets::bucketed(5, 160, BudgetPreset::Frugal, &ExpertLimits::default());
    assert_eq!(frugal.max_tokens, 1_650_000);
}

#[test]
fn legweight_bucket_wall_converts_at_resolved_not_nominal_factor() {
    // Gen-2 #750: bucketed() walls stay face-value; the engine
    // converts once at the RESOLVED finder factor. A finder
    // card at 100‰ read ratio resolves S1 read to 580 milli
    // (646_780 per-million), not the nominal 500 (579_500) —
    // wall, ceiling, carve and counter must share that scale.
    let mut rates = BTreeMap::new();
    rates.insert("finder-model".to_string(), card(1000, 100, Some(1000)));
    rates.insert("verifier-model".to_string(), card(1000, 100, Some(1000)));
    let s1 = resolve_leg_weights(
        Some(&rates),
        "finder-model",
        "verifier-model",
        LegWeightStage::S1K500,
    );
    assert_eq!(s1.finder_read_milli, 580);
    let resolved = leg_weight_factor_milli(u64::from(s1.finder_read_milli));
    assert_eq!(resolved, 646_780);
    assert_eq!(leg_weight_factor_milli(500), 579_500, "nominal S1 factor");
    let wall = LoopBudgets::bucketed(5, 160, BudgetPreset::Recommended, &ExpertLimits::default());
    assert_eq!(wall.max_tokens, 2_200_000, "bucketed stays face-value");
    assert_eq!(convert_leg_weighted(wall.max_tokens, resolved), 1_422_916);
}

#[test]
fn legweight_resolve_write_absent_card_uses_input_rate() {
    // Gen-3 #750: a present card with cache_write_nano absent
    // prices writes at the input rate (1000 milli), matching
    // effective_rates and leg_weight_stamp — not the 1250
    // catalogue fallback (that is for absent cards only).
    let mut rates = BTreeMap::new();
    rates.insert("finder-model".to_string(), card(1000, 100, None));
    rates.insert("verifier-model".to_string(), card(1000, 100, None));
    for stage in [LegWeightStage::S1K500, LegWeightStage::S3Price] {
        let w = resolve_leg_weights(Some(&rates), "finder-model", "verifier-model", stage);
        assert_eq!(w.finder_write_milli, 1000, "{}", stage.stamp());
        assert_eq!(w.verifier_write_milli, 1000, "{}", stage.stamp());
    }
}

#[test]
fn legweight_stage_stamp_validator_closed_set() {
    // Gen-3 #750: leg_weight_stage is container-supplied on
    // the OCI path, so the v3 validator accepts only the
    // closed stamp set (empty on pre-Slice-B rows), tying
    // the validator literals to LegWeightStage::stamp().
    let result_for = |stage: &str| ReviewResultV3 {
        schema_version: REVIEW_SCHEMA_VERSION_V3,
        status: ExecutionStatus::Success,
        review: Some(ReviewV3 {
            verdict: Verdict::Pass,
            summary: "clean".to_string(),
            findings: Vec::new(),
        }),
        meta: meta_with(None, 0, None, stage, 0, 0),
    };
    for stage in ["", "reporting", "s1-k500", "s2-k250", "s3-price"] {
        assert!(
            validate_review_result_v3(&result_for(stage)).is_ok(),
            "stamp {stage:?} must validate"
        );
    }
    for stage in [
        LegWeightStage::Reporting,
        LegWeightStage::S1K500,
        LegWeightStage::S2K250,
        LegWeightStage::S3Price,
    ] {
        assert!(
            validate_review_result_v3(&result_for(stage.stamp())).is_ok(),
            "LegWeightStage stamp {} must validate",
            stage.stamp()
        );
    }
    assert!(validate_review_result_v3(&result_for("bogus")).is_err());
    assert!(validate_review_result_v3(&result_for(&"x".repeat(4096))).is_err());
}

fn card(input: u64, read: u64, write: Option<u64>) -> UsdRates {
    UsdRates {
        input_nano: input,
        cache_read_nano: read,
        cache_write_nano: write,
        output_nano: input,
        reasoning_nano: None,
        long_context: None,
        context_tiers: Vec::new(),
    }
}

#[test]
fn legweight_resolve_card_cushion_catalogue_and_reporting() {
    let mut rates = BTreeMap::new();
    rates.insert("finder-model".to_string(), card(300, 6, Some(300)));
    rates.insert("verifier-model".to_string(), card(1000, 100, Some(1250)));
    // S1: card ratio + 480 cushion on read, capped at face.
    let s1 = resolve_leg_weights(
        Some(&rates),
        "finder-model",
        "verifier-model",
        LegWeightStage::S1K500,
    );
    assert_eq!(s1.finder_read_milli, 500);
    assert_eq!(s1.finder_write_milli, 1000);
    assert_eq!(s1.verifier_read_milli, 580);
    assert_eq!(s1.verifier_write_milli, 1250);
    // S3: pure price ratios, no cushion.
    let s3 = resolve_leg_weights(
        Some(&rates),
        "finder-model",
        "verifier-model",
        LegWeightStage::S3Price,
    );
    assert_eq!(s3.finder_read_milli, 20);
    assert_eq!(s3.verifier_read_milli, 100);
    // No card: catalogue ratios (finder 20/write 1000,
    // verifier 100/write 1250) plus the same cushion.
    let bare_s1 = resolve_leg_weights(
        None,
        "finder-model",
        "verifier-model",
        LegWeightStage::S1K500,
    );
    assert_eq!(bare_s1.finder_read_milli, 500);
    assert_eq!(bare_s1.finder_write_milli, 1000);
    assert_eq!(bare_s1.verifier_read_milli, 580);
    assert_eq!(bare_s1.verifier_write_milli, 1250);
    // Unknown model in a present card falls back the same way.
    let unknown = resolve_leg_weights(
        Some(&rates),
        "other-model",
        "verifier-model",
        LegWeightStage::S3Price,
    );
    assert_eq!(unknown.finder_read_milli, 20);
    assert_eq!(unknown.verifier_read_milli, 100);
}

#[test]
fn legweight_accumulator_keeps_raw_and_weighted_sums() {
    // `tokens` stays the face sum (USD mix conversion); the
    // weighted sum tracks enforcement units alongside.
    let mut acc = UsdAccumulator::with_leg_weights(500, 1000);
    acc.add(Some(&reconciled()), None);
    assert_eq!(acc.tokens, 10_700);
    assert_eq!(acc.weighted_tokens, 6_700);
    let mut face = UsdAccumulator::default();
    face.add(Some(&reconciled()), None);
    assert_eq!(face.weighted_tokens, face.tokens);
}

#[test]
fn legweight_s3_matches_billed_equivalent_on_clean_legs() {
    // At price-ratio weights the enforcement count equals the
    // reporting slice's billed-equivalent figure (exact-ratio
    // card, leg-priced response, no upstream rung).
    let rates = card(1000, 100, Some(1000));
    let u = reconciled();
    let (equiv, incomplete) = billed_equivalent_tokens(Some(&u), Some(&rates));
    assert_eq!(equiv, Some(3_500));
    assert!(!incomplete);
    assert_eq!(weighted_countable_tokens(&u, 100, 1000), 3_500);
}

#[test]
fn legweight_s1_pool_geometry_and_drain_line() {
    // Converted B2 geometry at S1 (ceiling 6M, wall 4.0M,
    // carve converted): cap' = min(ceiling' - carve', wall' x 3).
    let ceiling_w = convert_leg_weighted(6_000_000, 579_500);
    let wall_w = convert_leg_weighted(4_000_000, 579_500);
    let carve_w = convert_leg_weighted(VERIFIER_MINIMUM_TOKENS, 579_500);
    let cap = pool_cap_tokens(ceiling_w, wall_w, 3, carve_w);
    assert_eq!(cap, 3_419_050);
    // Drain line: cap less two other lanes' held floors
    // (25% of wall' each) = 2,260,050 counted' — the raw
    // 3.9M line at h_ref, in weighted units.
    let floor = wall_w / 4;
    assert_eq!(cap - 2 * floor, 2_260_050);
}

fn meta_with(
    counted: Option<u64>,
    cached: u64,
    weighted: Option<u64>,
    stage: &str,
    incomplete_n: u32,
    cached_incomplete: u32,
) -> RunMetaV3 {
    RunMetaV3 {
        engine_version: "caduceus-engine-test".to_string(),
        finder_model: Some("finder-model".to_string()),
        verifier_model: Some("verifier-model".to_string()),
        synth_model: None,
        usage: Some(usage(
            Some(100),
            Some(50),
            Some(150),
            None,
            None,
            None,
            None,
            None,
        )),
        tool_calls: 1,
        started_at: None,
        finished_at: None,
        migrated_from_schema_version: None,
        rubric_version: None,
        gate_ran: false,
        lane_failures: Vec::new(),
        degraded_reason: None,
        usage_calls_total: 10,
        usage_prompt_n: 10,
        usage_completion_n: 10,
        usage_total_n: 10,
        usd_ceiling_micro: 0,
        usd_pooled_micro: 0,
        usd_upstream_micro: 0,
        usd_computed_micro: 0,
        usd_estimated_micro: 0,
        usd_unavailable_n: 0,
        billed_equiv_tokens: None,
        billed_equiv_incomplete_n: incomplete_n,
        counted_face_tokens: counted,
        weighted_charged_tokens: weighted,
        cached_read_tokens: cached,
        cached_read_incomplete_n: cached_incomplete,
        leg_weight_stage: stage.to_string(),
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

fn render(meta: &RunMetaV3) -> String {
    let review = ReviewV3 {
        verdict: Verdict::Pass,
        summary: "clean".to_string(),
        findings: Vec::new(),
    };
    // Leak is test-local and intentional (render borrows).
    let review: &'static ReviewV3 = Box::leak(Box::new(review));
    render_sticky_comment_v3(&RenderInputV3 {
        review,
        meta: Some(meta),
        reviewed_head_sha: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        current_head_sha: None,
        review_generation: 1,
        publication_mode: PublicationMode::Update,
        repo_full_name: None,
        show_spend: true,
        min_display_confidence: None,
    })
}

#[test]
fn legweight_tokens_line_s1_reporting_and_migrated() {
    // #811 compact tokens line: face Input/Output per-field
    // sums from the pooled usage plus the stamped cached
    // reads. The old §1g counted/weighted/pool line is gone
    // (weighting is accounting-internal now; the face sums
    // shown directly cannot be hidden by it).
    let s1 = meta_with(Some(2_970_000), 2_470_000, Some(540_000), "s1-k500", 0, 0);
    let out = render(&s1);
    assert!(
        out.contains("Input 100 · Output 50 · Cached 2,470,000"),
        "S1 tokens line present:\n{out}"
    );
    // Reporting stage: unreported cache-read legs mark the
    // cached figure approximate (gen-4 #750: from the
    // dedicated count, never the billed-equivalent signal).
    let reporting = meta_with(
        Some(2_970_000),
        2_470_000,
        Some(2_970_000),
        "reporting",
        3,
        2,
    );
    let out = render(&reporting);
    assert!(
        out.contains("Input 100 · Output 50 · Cached ~2,470,000"),
        "reporting tokens line present:\n{out}"
    );
    // Billed-equivalent incompleteness alone (e.g. no rate
    // card configured) must NOT mark exact cached reads.
    let billed_only = meta_with(
        Some(2_970_000),
        2_470_000,
        Some(2_970_000),
        "reporting",
        3,
        0,
    );
    let out = render(&billed_only);
    assert!(
        out.contains("Input 100 · Output 50 · Cached 2,470,000"),
        "billed incomplete alone leaves cached reads exact:\n{out}"
    );
    assert!(
        !out.contains("Cached ~"),
        "no approximate marker from billed signal alone:\n{out}"
    );
    // Migrated rows (no stamped figures) omit the Cached
    // segment; Input/Output still render from pooled usage.
    let migrated = meta_with(None, 0, None, "", 0, 0);
    let out = render(&migrated);
    assert!(
        out.contains("Input 100 · Output 50\n"),
        "migrated tokens line present:\n{out}"
    );
    assert!(
        !out.contains("· Cached") && !out.contains("Cached 0"),
        "migrated rows omit the Cached segment:\n{out}"
    );
}

#[test]
fn legweight_tokens_line_untracked_fields_render_dash() {
    // Gen-2 #815 warning: pooled usage present but a field
    // untracked renders `—` for that segment — never a
    // synthesized zero — while tracked segments and the
    // stamped Cached segment still render.
    let mut no_prompt = meta_with(
        Some(2_970_000),
        2_470_000,
        Some(2_970_000),
        "reporting",
        0,
        0,
    );
    no_prompt
        .usage
        .as_mut()
        .expect("usage present")
        .prompt_tokens = None;
    let out = render(&no_prompt);
    assert!(
        out.contains("Input — · Output 50 · Cached 2,470,000"),
        "untracked prompt renders dash:\n{out}"
    );
    assert!(!out.contains("Input 0"), "never a synthesized zero:\n{out}");

    let mut no_completion = meta_with(
        Some(2_970_000),
        2_470_000,
        Some(2_970_000),
        "reporting",
        0,
        0,
    );
    no_completion
        .usage
        .as_mut()
        .expect("usage present")
        .completion_tokens = None;
    let out = render(&no_completion);
    assert!(
        out.contains("Input 100 · Output — · Cached 2,470,000"),
        "untracked completion renders dash:\n{out}"
    );
    assert!(
        !out.contains("Output 0"),
        "never a synthesized zero:\n{out}"
    );
}
