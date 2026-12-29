//! USD ceiling judging: pure pricing-engine pins
//! (fairness ladder, worked example, rounding, mix-weighted
//! conversion) plus engine-level launch/pre-gate pins through
//! a trimmed copy of the synth_ceiling harness.

use std::collections::{BTreeMap, VecDeque};
use std::path::Path;
use std::process::Command;
use std::sync::Mutex;

use caduceus::infra::config::{Config, UsdLongContextRates, UsdRates};
use caduceus::infra::error::CaduceusResult;
use caduceus::llm::client::ChatClient;
use caduceus::llm::types::{ChatRequest, ChatResponse};
use caduceus::repo::mirror::BareMirror;
use caduceus::review::engine::prep::{build_prep, PrepBundle, PrepInputs};
use caduceus::review::engine::synth::SYNTH_INSTRUCTION;
use caduceus::review::engine::tools::RepoTools;
use caduceus::review::engine::usd::{
    affordable_tokens, billed_equivalent_tokens, format_micro_usd, format_micro_usd_cents,
    judge_response, CostSource, UsdAccumulator,
};
use caduceus::review::engine::{run_engine, EngineInputs};
use caduceus::review::{RepositoryId, ReviewTarget, TokenUsage};
use caduceus::worktree::GitRunner;
#[path = "../fixtures/mod.rs"]
mod fixtures;

use fixtures::tempdir;

// ---------------------------------------------------------------------------
// Pure pricing-engine pins
// ---------------------------------------------------------------------------

fn standard_card() -> UsdRates {
    UsdRates {
        input_nano: 300_000_000,
        cache_read_nano: 6_000_000,
        cache_write_nano: None,
        output_nano: 1_200_000_000,
        reasoning_nano: None,
        long_context: None,
        context_tiers: Vec::new(),
    }
}

/// Worked-example shape: prompt 1,000,000 (200,000 cached),
/// completion 50,000 (10,000 reasoning), no cache writes.
fn worked_example_usage() -> TokenUsage {
    TokenUsage {
        prompt_tokens: Some(1_000_000),
        completion_tokens: Some(50_000),
        total_tokens: Some(1_050_000),
        input_uncached: Some(800_000),
        cache_read: Some(200_000),
        cache_write: Some(0),
        output_visible: Some(40_000),
        reasoning: Some(10_000),
        reported_charged_micro_usd: None,
        upstream_micro_usd: None,
        is_byok: None,
        legs_complete: true,
        ..Default::default()
    }
}

#[test]
fn worked_example_judges_identically_at_standard_rates() {
    let (micro, source, complete) =
        judge_response(Some(&worked_example_usage()), Some(&standard_card()));
    assert_eq!(
        micro, 301_200,
        "$0.3012 = 240000 + 1200 + 48000 + 12000 µUSD"
    );
    assert_eq!(source, CostSource::Computed);
    assert!(complete);
}

// ---------------------------------------------------------------------------
// Billed-equivalent reporting pins (telemetry only)
// ---------------------------------------------------------------------------

#[test]
fn billed_equivalent_weights_cache_legs_at_card_ratios() {
    let (equiv, incomplete) =
        billed_equivalent_tokens(Some(&worked_example_usage()), Some(&standard_card()));
    assert_eq!(equiv, Some(1_004_000), "800k + 200k×0.02 + 40k×4 + 10k×4");
    assert!(!incomplete);
}

#[test]
fn billed_equivalent_reconciled_legs_are_exact_despite_flag() {
    let mut usage = worked_example_usage();
    usage.cache_write = None;
    usage.legs_complete = false;
    let (equiv, incomplete) = billed_equivalent_tokens(Some(&usage), Some(&standard_card()));
    assert_eq!(equiv, Some(1_004_000));
    assert!(
        !incomplete,
        "legs reconcile to the total: write pinned at 0"
    );
}

#[test]
fn billed_equivalent_incomplete_when_legs_do_not_reconcile() {
    let mut usage = worked_example_usage();
    usage.cache_read = None;
    usage.legs_complete = false;
    let (equiv, incomplete) = billed_equivalent_tokens(Some(&usage), Some(&standard_card()));
    assert_eq!(equiv, Some(1_000_000), "unreported cache leg prices at 0");
    assert!(incomplete);
}

#[test]
fn billed_equivalent_unavailable_shapes() {
    let card = standard_card();
    assert_eq!(billed_equivalent_tokens(None, Some(&card)), (None, false));
    assert_eq!(
        billed_equivalent_tokens(Some(&worked_example_usage()), None),
        (None, true),
        "usage without a rate card forms no figure"
    );
    let blind = TokenUsage::default();
    assert_eq!(
        billed_equivalent_tokens(Some(&blind), Some(&card)),
        (None, true),
        "usage without any token basis forms no figure"
    );
}

#[test]
fn billed_equivalent_upstream_converts_at_input_rate() {
    let mut usage = worked_example_usage();
    usage.upstream_micro_usd = Some(300);
    let (equiv, incomplete) = billed_equivalent_tokens(Some(&usage), Some(&standard_card()));
    assert_eq!(
        equiv,
        Some(1_000),
        "300 µUSD at the 300 nano/token input rate"
    );
    assert!(!incomplete, "reported figure needs no leg reconstruction");
}

#[test]
fn billed_equivalent_total_only_and_free_model() {
    let total_only = TokenUsage {
        total_tokens: Some(1_000),
        ..TokenUsage::default()
    };
    let (equiv, incomplete) = billed_equivalent_tokens(Some(&total_only), Some(&standard_card()));
    assert_eq!(
        equiv,
        Some(4_000),
        "total at the max standard rate (rung-4 mirror)"
    );
    assert!(incomplete);

    let free = UsdRates {
        input_nano: 0,
        cache_read_nano: 0,
        cache_write_nano: None,
        output_nano: 0,
        reasoning_nano: None,
        long_context: None,
        context_tiers: Vec::new(),
    };
    let (equiv, incomplete) = billed_equivalent_tokens(Some(&worked_example_usage()), Some(&free));
    assert_eq!(equiv, Some(1_050_000), "declared-free model counts at par");
    assert!(!incomplete);
}

#[test]
fn upstream_basis_wins_and_charged_never_judges() {
    let card = standard_card();
    let mut usage = worked_example_usage();
    usage.upstream_micro_usd = Some(10);
    usage.reported_charged_micro_usd = Some(999_999_999);
    let (micro, source, _) = judge_response(Some(&usage), Some(&card));
    assert_eq!(micro, 10, "rung 1 upstream wins outright; legs not summed");
    assert_eq!(source, CostSource::Upstream);

    usage.upstream_micro_usd = None;
    let (micro, source, _) = judge_response(Some(&usage), Some(&card));
    assert_eq!(
        micro, 301_200,
        "charged amount is telemetry, never the basis"
    );
    assert_eq!(source, CostSource::Computed);
}

#[test]
fn upstream_basis_needs_no_rates() {
    let mut usage = worked_example_usage();
    usage.upstream_micro_usd = Some(301_200);
    let (micro, source, _) = judge_response(Some(&usage), None);
    assert_eq!(micro, 301_200);
    assert_eq!(source, CostSource::Upstream);
}

#[test]
fn accumulator_splits_by_judged_source() {
    let card = standard_card();
    let mut acc = UsdAccumulator::default();

    // Rung 1: upstream basis judges directly.
    let mut upstream = worked_example_usage();
    upstream.upstream_micro_usd = Some(10);
    acc.add(Some(&upstream), Some(&card));

    // Rung 2: legs complete, priced at standard rates.
    acc.add(Some(&worked_example_usage()), Some(&card));

    // Rung 3: partial legs (prompt/completion only, no detail
    // split) — superset quantities at standard rates:
    // 1,000,000 × $0.30/Mtok + 50,000 × $1.20/Mtok = $0.36.
    let partial = TokenUsage {
        prompt_tokens: Some(1_000_000),
        completion_tokens: Some(50_000),
        total_tokens: Some(1_050_000),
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
    };
    acc.add(Some(&partial), Some(&card));

    // Rung 5: no usage at all, and usage with no rate card —
    // both judge $0 and count as missing coverage.
    acc.add(None, Some(&card));
    acc.add(Some(&worked_example_usage()), None);

    assert_eq!(acc.upstream_micro, 10, "rung-1 split");
    assert_eq!(acc.computed_micro, 301_200, "rung-2 split");
    assert_eq!(acc.estimated_micro, 360_000, "rung-3 split");
    assert_eq!(acc.missing, 2, "only Unavailable responses count missing");
    assert_eq!(
        acc.unavailable_n, 1,
        "only the rateless token-basis row counts unavailable"
    );
    assert_eq!(
        acc.micro_usd,
        acc.upstream_micro + acc.computed_micro + acc.estimated_micro,
        "judged total equals the per-source split sum"
    );
    assert_eq!(acc.micro_usd, 661_210);
}

#[test]
fn unavailable_counter_counts_only_rateless_token_basis_responses() {
    let zero_card = UsdRates {
        input_nano: 0,
        cache_read_nano: 0,
        cache_write_nano: None,
        output_nano: 0,
        reasoning_nano: None,
        long_context: None,
        context_tiers: Vec::new(),
    };
    let mut acc = UsdAccumulator::default();
    // Rateless with a token basis: counts.
    acc.add(Some(&worked_example_usage()), None);
    // Absent usage: missing only.
    acc.add(None, None);
    // Usage object with no token figures: missing only.
    acc.add(Some(&TokenUsage::default()), None);
    // Upstream witness needs no card: does not count.
    let mut upstream = worked_example_usage();
    upstream.upstream_micro_usd = Some(10);
    acc.add(Some(&upstream), None);
    // Operator-declared $0 card judges Computed: does not count.
    acc.add(Some(&worked_example_usage()), Some(&zero_card));
    // A priced card: does not count.
    acc.add(Some(&worked_example_usage()), Some(&standard_card()));
    assert_eq!(acc.unavailable_n, 1, "only the rateless basis row counts");
    assert_eq!(acc.missing, 3, "absent/basis-less rows still count missing");
    acc.add(Some(&worked_example_usage()), None);
    assert_eq!(acc.unavailable_n, 2);
}

#[tokio::test]
async fn engine_meta_persists_usd_ceiling_pooled_and_source_splits() {
    // Footer wiring pin: a ceiling-set run with one judged
    // source per stage — finder Computed ($0.3012), verifier
    // Upstream ($0.50), synth Estimated ($0.36) — persists all
    // five meta usd_* scalars. Every value is distinct, so any
    // positional transposition at the build_meta call site
    // (five same-typed u64s) fails an assertion below.
    let root = tempdir("usd-meta-wiring");
    let mut h = harness(&root).await;
    set_usd(&mut h, Some(100_000_000), both_models(standard_card()));
    let prep = prep_for(&h).await;
    let verdict = r#"{"verdict":"confirmed","confidence":95,"rationale":"Confirmed by reread.","category_agrees":true}"#;
    let mut verifier_usage = worked_example_usage();
    verifier_usage.upstream_micro_usd = Some(500_000);
    let synth_usage = TokenUsage {
        prompt_tokens: Some(1_000_000),
        completion_tokens: Some(50_000),
        total_tokens: Some(1_050_000),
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
    };
    let client = StageClient::new(
        vec![with_usage(
            text_response(FINDING_JSON, "fake-model"),
            worked_example_usage(),
        )],
        vec![with_usage(
            text_response(verdict, "fake-verifier"),
            verifier_usage,
        )],
        vec![SynthStep::Respond(with_usage(
            text_response("Summary.", "fake-model"),
            synth_usage,
        ))],
    );
    // Huge tier wall: only the USD governor is on trial.
    let budgets = caduceus::review::engine::r#loop::LoopBudgets {
        max_tokens: 100_000_000,
        ..caduceus::review::engine::r#loop::LoopBudgets::default()
    };
    let (result, _) = run_engine(
        &client,
        &prep,
        &h.tools,
        &inputs_with_budgets(&h.cfg, budgets),
    )
    .await
    .expect("run publishes");
    assert_eq!(
        *client.verifier_calls.lock().expect("lock"),
        1,
        "gate entered: all three stages judged"
    );
    assert_eq!(result.meta.usd_ceiling_micro, 100_000_000, "ceiling echo");
    assert_eq!(result.meta.usd_computed_micro, 301_200, "finder split");
    assert_eq!(result.meta.usd_upstream_micro, 500_000, "verifier split");
    assert_eq!(result.meta.usd_estimated_micro, 360_000, "synth split");
    assert_eq!(
        result.meta.usd_pooled_micro, 1_161_200,
        "pooled judged spend across stages"
    );
    assert_eq!(
        result.meta.usd_unavailable_n, 0,
        "upstream-witnessed and card-priced responses never count unavailable"
    );
}

#[test]
fn partial_legs_price_at_superset_quantities() {
    // Trio only (details absent): prompt×input + completion×output
    // = $0.36 on the worked-example shape (round numbers: 1,000,000×$0.30/M +
    // 50,000×$1.20/M), labelled estimated.
    let usage = TokenUsage {
        prompt_tokens: Some(1_000_000),
        completion_tokens: Some(50_000),
        total_tokens: Some(1_050_000),
        ..Default::default()
    };
    let (micro, source, complete) = judge_response(Some(&usage), Some(&standard_card()));
    assert_eq!(
        micro, 360_000,
        "totals-based superset pricing (+19.5% vs legs-exact)"
    );
    assert_eq!(source, CostSource::Estimated);
    assert!(!complete);
}

#[test]
fn total_only_response_prices_at_max_rate() {
    let usage = TokenUsage {
        total_tokens: Some(1_050_000),
        ..Default::default()
    };
    let (micro, source, _) = judge_response(Some(&usage), Some(&standard_card()));
    assert_eq!(micro, 1_260_000, "1.05M × $1.20/M max standard rate");
    assert_eq!(source, CostSource::Estimated);
}

#[test]
fn blind_responses_are_unavailable_not_computed_zero() {
    let card = standard_card();
    assert_eq!(
        judge_response(None, Some(&card)).1,
        CostSource::Unavailable,
        "no usage object at all"
    );
    let charged_only = TokenUsage {
        reported_charged_micro_usd: Some(500_000),
        ..Default::default()
    };
    let (micro, source, _) = judge_response(Some(&charged_only), Some(&card));
    assert_eq!(
        micro, 0,
        "charged telemetry never fills a token-blind response"
    );
    assert_eq!(source, CostSource::Unavailable);
}

/// T5f decision pin: `reported_charged_micro_usd` is
/// KEPT as divergence telemetry and pinned unread — varying
/// it (absent, zero, huge) moves neither the judged figure
/// nor the billed-equivalent figure on a complete-legs row.
#[test]
fn reported_charged_never_moves_judged_or_billed_figures() {
    let card = standard_card();
    let base = worked_example_usage();
    let judged = judge_response(Some(&base), Some(&card));
    let billed = billed_equivalent_tokens(Some(&base), Some(&card));
    for charged in [Some(0), Some(1), Some(999_999_999)] {
        let mut usage = base.clone();
        usage.reported_charged_micro_usd = charged;
        assert_eq!(
            judge_response(Some(&usage), Some(&card)),
            judged,
            "judged figure ignores reported_charged ({charged:?})"
        );
        assert_eq!(
            billed_equivalent_tokens(Some(&usage), Some(&card)),
            billed,
            "billed-equivalent figure ignores reported_charged ({charged:?})"
        );
    }
}

#[test]
fn declared_zero_rates_judge_computed_zero() {
    let free = UsdRates {
        input_nano: 0,
        cache_read_nano: 0,
        cache_write_nano: None,
        output_nano: 0,
        reasoning_nano: None,
        long_context: None,
        context_tiers: Vec::new(),
    };
    let (micro, source, _) = judge_response(Some(&worked_example_usage()), Some(&free));
    assert_eq!(micro, 0);
    assert_eq!(
        source,
        CostSource::Computed,
        "$0 by configuration is not missing coverage"
    );
}

#[test]
fn missing_rate_card_is_unavailable() {
    let (micro, source, _) = judge_response(Some(&worked_example_usage()), None);
    assert_eq!(micro, 0);
    assert_eq!(source, CostSource::Unavailable);
}

#[test]
fn long_context_tier_applies_per_response_by_billable_input() {
    let mut card = standard_card();
    card.long_context = Some(UsdLongContextRates {
        threshold_tokens: 900_000,
        input_nano: None,
        cache_read_nano: None,
        cache_write_nano: None,
        output_nano: Some(2_400_000_000),
        reasoning_nano: None,
    });
    // Billable input 1,000,000 ≥ 900,000: output+reasoning legs
    // price at the tier's $2.40/Mtok; input legs at base rates.
    let (micro, _, _) = judge_response(Some(&worked_example_usage()), Some(&card));
    assert_eq!(
        micro,
        240_000 + 1_200 + 96_000 + 12_000,
        "tier output applies; tier reasoning unset falls back to base output rate"
    );
    // Below threshold the base card applies unchanged.
    let mut small = worked_example_usage();
    small.prompt_tokens = Some(1000);
    small.input_uncached = Some(800);
    small.cache_read = Some(200);
    small.total_tokens = Some(1050);
    let (micro, _, _) = judge_response(Some(&small), Some(&card));
    assert_eq!(
        micro, 60_241,
        "800×$0.30 + 200×$0.006 + 40000×$1.20 + 10000×$1.20 per Mtok, rounded once"
    );
}

#[test]
fn cache_write_defaults_to_input_rate_reasoning_to_output() {
    let mut usage = worked_example_usage();
    usage.cache_write = Some(100_000);
    usage.input_uncached = Some(700_000);
    let (micro, _, _) = judge_response(Some(&usage), Some(&standard_card()));
    assert_eq!(
        micro,
        210_000 + 1_200 + 30_000 + 48_000 + 12_000,
        "cache_write leg priced at the (default) input rate"
    );
}

#[test]
fn per_response_rounding_is_half_up() {
    let card = UsdRates {
        input_nano: 500_000_000,
        cache_read_nano: 0,
        cache_write_nano: None,
        output_nano: 0,
        reasoning_nano: None,
        long_context: None,
        context_tiers: Vec::new(),
    };
    let one = TokenUsage {
        prompt_tokens: Some(1),
        completion_tokens: Some(0),
        input_uncached: Some(1),
        ..Default::default()
    };
    let (micro, _, _) = judge_response(Some(&one), Some(&card));
    assert_eq!(micro, 1, "1 token × $0.50/Mtok = 0.5µ rounds half-up to 1");
}

#[test]
fn affordable_conversion_uses_accumulated_mix() {
    // $1.1988 remaining at the run's mix ($0.3012 / 1.05M
    // tokens) affords ≈4.18M tokens — not the 0.999M a max-rate
    // conversion would allow.
    let affordable = affordable_tokens(1_198_800, &standard_card(), 301_200, 1_050_000);
    assert_eq!(
        affordable, 4_179_083,
        "floor(1_198_800 × 1_050_000 / 301_200)"
    );
}

#[test]
fn affordable_conversion_falls_back_to_max_rate_without_history() {
    let affordable = affordable_tokens(1_500_000, &standard_card(), 0, 0);
    assert_eq!(affordable, 1_250_000, "$1.50 / $1.20-per-Mtok at max rate");
    let free = UsdRates {
        input_nano: 0,
        cache_read_nano: 0,
        cache_write_nano: None,
        output_nano: 0,
        reasoning_nano: None,
        long_context: None,
        context_tiers: Vec::new(),
    };
    assert_eq!(
        affordable_tokens(1_500_000, &free, 0, 0),
        u64::MAX,
        "free model unbounded"
    );
}

#[test]
fn format_micro_usd_trims_trailing_zeros() {
    assert_eq!(format_micro_usd(0), "0");
    assert_eq!(format_micro_usd(301_200), "0.3012");
    assert_eq!(format_micro_usd(1_500_000), "1.5");
    assert_eq!(format_micro_usd(400_000), "0.4");
    assert_eq!(format_micro_usd(1_000_001), "1.000001");
    assert_eq!(format_micro_usd(1_234_567_890_000), "1,234,567.89");
    assert_eq!(format_micro_usd(2_000_000_000_000), "2,000,000");
}

#[test]
fn format_micro_usd_cents_rounds_half_up_at_boundaries() {
    // Compact judged line: always 2dp, thousands-grouped,
    // half-up at the half-cent with carry into dollars.
    assert_eq!(format_micro_usd_cents(0), "0.00");
    assert_eq!(format_micro_usd_cents(4_999), "0.00");
    assert_eq!(format_micro_usd_cents(5_000), "0.01");
    assert_eq!(format_micro_usd_cents(171_537), "0.17");
    assert_eq!(format_micro_usd_cents(500_000), "0.50");
    assert_eq!(format_micro_usd_cents(999_999), "1.00");
    assert_eq!(format_micro_usd_cents(1_500_000), "1.50");
    assert_eq!(format_micro_usd_cents(999_995_000), "1,000.00");
    assert_eq!(format_micro_usd_cents(1_234_567_890_000), "1,234,567.89");
    assert_eq!(format_micro_usd_cents(2_000_000_000_000), "2,000,000.00");
}

// ---------------------------------------------------------------------------
// Engine-level launch / pre-gate pins (trimmed synth harness)
// ---------------------------------------------------------------------------

#[derive(Debug)]
enum SynthStep {
    Respond(ChatResponse),
}

#[derive(Default)]
struct StageClient {
    finder: Mutex<VecDeque<ChatResponse>>,
    verifier: Mutex<VecDeque<ChatResponse>>,
    synth: Mutex<VecDeque<SynthStep>>,
    verifier_calls: Mutex<u32>,
}

impl StageClient {
    fn new(finder: Vec<ChatResponse>, verifier: Vec<ChatResponse>, synth: Vec<SynthStep>) -> Self {
        Self {
            finder: Mutex::new(finder.into()),
            verifier: Mutex::new(verifier.into()),
            synth: Mutex::new(synth.into()),
            ..Self::default()
        }
    }
}

impl ChatClient for StageClient {
    fn complete(
        &self,
        request: ChatRequest,
        _cancel: Option<tokio_util::sync::CancellationToken>,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = CaduceusResult<ChatResponse>> + Send + '_>,
    > {
        let first = request
            .messages
            .first()
            .and_then(|m| m.content.as_deref())
            .unwrap_or("")
            .to_string();
        if first.contains("## Lane focus") {
            // Finder requests also carry a response_format, so
            // lane focus must route before the verifier branch.
            let response = self
                .finder
                .lock()
                .expect("lock")
                .pop_front()
                .unwrap_or_else(empty_finder);
            return Box::pin(async move { Ok(response) });
        }
        if first.starts_with(SYNTH_INSTRUCTION) {
            let step = self
                .synth
                .lock()
                .expect("lock")
                .pop_front()
                .unwrap_or(SynthStep::Respond(text_response("", "")));
            return Box::pin(async move {
                match step {
                    SynthStep::Respond(response) => Ok(response),
                }
            });
        }
        if request.response_format.is_some() {
            *self.verifier_calls.lock().expect("lock") += 1;
            let response = self
                .verifier
                .lock()
                .expect("lock")
                .pop_front()
                .unwrap_or_else(|| {
                    text_response(
                        r#"{"verdict":"confirmed","confidence":95,"rationale":"Confirmed by reread.","category_agrees":true}"#,
                        "fake-verifier",
                    )
                });
            return Box::pin(async move { Ok(response) });
        }
        let response = self
            .finder
            .lock()
            .expect("lock")
            .pop_front()
            .unwrap_or_else(empty_finder);
        Box::pin(async move { Ok(response) })
    }
}

fn text_response(body: &str, model: &str) -> ChatResponse {
    ChatResponse {
        content: Some(body.to_string()),
        tool_calls: Vec::new(),
        raw_message: None,
        usage: None,
        model: model.to_string(),
        finish_reason: Some("stop".to_string()),
        http_attempts: 0,
        retry_sleep_ms: 0,
    }
}

fn with_usage(mut response: ChatResponse, usage: TokenUsage) -> ChatResponse {
    response.usage = Some(usage);
    response
}

fn empty_finder() -> ChatResponse {
    text_response(r#"{"findings":[]}"#, "fake-model")
}

const FINDING_JSON: &str = r#"{"findings":[{"severity":"warning","category":"correctness","confidence":80,"title":"loud print","body":"println in library code","path":"src/main.rs","line":2,"line_end":2,"symbol":null,"evidence":[{"path":"src/main.rs","line_start":2,"line_end":2}],"repro":null,"remediation":null}]}"#;

fn run_command(cmd: &mut Command) {
    let output = cmd.output().expect("run command");
    assert!(
        output.status.success(),
        "command failed: {:?}\n{}",
        cmd,
        String::from_utf8_lossy(&output.stderr)
    );
}

fn commit_all(dir: &Path, message: &str) -> String {
    run_command(Command::new("git").current_dir(dir).args(["add", "-A"]));
    run_command(Command::new("git").current_dir(dir).args([
        "-c",
        "user.email=t@t",
        "-c",
        "user.name=t",
        "commit",
        "-qm",
        message,
    ]));
    let output = Command::new("git")
        .current_dir(dir)
        .args(["rev-parse", "HEAD"])
        .output()
        .expect("rev-parse");
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

struct Harness {
    cfg: Config,
    _runner: GitRunner,
    mirror: BareMirror,
    tools: RepoTools,
    target: ReviewTarget,
}

async fn harness(root: &Path) -> Harness {
    let work = root.join("work");
    std::fs::create_dir_all(work.join("src")).expect("mkdir src");
    run_command(
        Command::new("git")
            .current_dir(&work)
            .args(["init", "-q", "-b", "main"]),
    );
    std::fs::write(work.join("src/main.rs"), "fn main() {}\n").expect("write base");
    let base = commit_all(&work, "base");
    std::fs::write(
        work.join("src/main.rs"),
        "fn main() {\n    println!(\"world\");\n}\n",
    )
    .expect("write head");
    let head = commit_all(&work, "head");
    let remote = root.join("remote.git");
    run_command(Command::new("git").args([
        "clone",
        "--bare",
        "-q",
        &work.to_string_lossy(),
        &remote.to_string_lossy(),
    ]));
    let mut cfg = Config::test_defaults(root);
    cfg.repo_storage_root = root.join("repos");
    cfg.git_timeout_seconds = 30;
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
    Harness {
        cfg,
        _runner: runner,
        mirror,
        tools,
        target,
    }
}

async fn prep_for(h: &Harness) -> PrepBundle {
    build_prep(
        &h.mirror,
        &h._runner,
        &h.target,
        PrepInputs {
            pr_title: "USD test PR",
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

fn set_usd(h: &mut Harness, ceiling_micro: Option<u64>, rates: BTreeMap<String, UsdRates>) {
    h.cfg.review = Some(caduceus::infra::config::ReviewConfig {
        instruction: String::new(),
        show_spend: false,
        tool_batching: false,
        coverage_token_nudge: false,
        saturation_clean_exit_guard: false,
        checks_enabled: true,
        min_display_confidence: None,
        draft_pull_requests: false,
        rerun_command: "/caduceus review".to_string(),
        fork_policy: None,
        publication_mode: caduceus::infra::config::PublicationMode::Update,
        engine: caduceus::infra::config::ReviewEngine::Oci,
        gate_mode: caduceus::infra::config::GateMode::SeverityVerdict,
        require_ci_pass: true,
        cancel_if_merged: true,
        merge_poll_interval_seconds: 30,
        token_ceiling: 6_000_000,
        max_changed_files: caduceus::infra::config::DEFAULT_MAX_CHANGED_FILES,
        budget_preset: caduceus::infra::config::BudgetPreset::Recommended,
        limits: caduceus::infra::config::ExpertLimits::default(),
        usd_ceiling_micro: ceiling_micro,
        usd_pricing_lookup: false,
        usd_rates: rates,
        usd_rate_sources: Default::default(),
    });
}

fn both_models(card: UsdRates) -> BTreeMap<String, UsdRates> {
    BTreeMap::from([
        ("fake-model".to_string(), card.clone()),
        ("fake-verifier".to_string(), card),
    ])
}

fn inputs<'a>(cfg: &'a Config) -> EngineInputs<'a> {
    inputs_with_budgets(
        cfg,
        caduceus::review::engine::r#loop::LoopBudgets::default(),
    )
}

fn inputs_with_budgets<'a>(
    cfg: &'a Config,
    budgets: caduceus::review::engine::r#loop::LoopBudgets,
) -> EngineInputs<'a> {
    EngineInputs {
        voice_cfg: cfg,
        secret: None,
        instruction: None,
        model: "fake-model".to_string(),
        verifier_model: "fake-verifier".to_string(),
        cancel: None,
        use_tools: false,
        budgets,
        coverage_nudge_prototype: false,
        started_at: None,
        finished_at: None,
        prep_timings: None,
    }
}

#[tokio::test]
async fn usd_pre_gate_binds_names_usd_and_skips_verifier() {
    // Finder spend priced at standard rates ($0.3012) crosses a
    // $0.001 USD ceiling while every token ceiling stays far
    // away: the gate stays off, the note names USD, zero
    // verifier sends, findings still publish.
    let root = tempdir("usd-pre-gate");
    let mut h = harness(&root).await;
    set_usd(&mut h, Some(1_000), both_models(standard_card()));
    let prep = prep_for(&h).await;
    let client = StageClient::new(
        vec![with_usage(
            text_response(FINDING_JSON, "fake-model"),
            worked_example_usage(),
        )],
        vec![],
        vec![SynthStep::Respond(text_response("Summary.", "fake-model"))],
    );
    let (result, _capture) = run_engine(&client, &prep, &h.tools, &inputs(&h.cfg))
        .await
        .expect("run publishes");
    assert_eq!(
        *client.verifier_calls.lock().expect("lock"),
        0,
        "USD pre-gate breach keeps the verifier off"
    );
    let degraded = result.meta.degraded_reason.as_deref().unwrap_or("");
    assert!(
        degraded.contains("usd_ceiling_pre_gate"),
        "note names the USD binder: {degraded}"
    );
    assert!(!result.meta.gate_ran);
}

#[tokio::test]
async fn upstream_basis_decides_pre_gate_both_ways() {
    // Upstream over the ceiling with trivial legs: gate off.
    let root = tempdir("usd-upstream-over");
    let mut h = harness(&root).await;
    set_usd(&mut h, Some(1_500_000), both_models(standard_card()));
    let prep = prep_for(&h).await;
    let mut usage = worked_example_usage();
    usage.upstream_micro_usd = Some(2_000_000);
    let client = StageClient::new(
        vec![with_usage(text_response(FINDING_JSON, "fake-model"), usage)],
        vec![],
        vec![SynthStep::Respond(text_response("Summary.", "fake-model"))],
    );
    let (result, _) = run_engine(&client, &prep, &h.tools, &inputs(&h.cfg))
        .await
        .expect("run publishes");
    assert_eq!(*client.verifier_calls.lock().expect("lock"), 0);
    assert!(result
        .meta
        .degraded_reason
        .as_deref()
        .unwrap_or("")
        .contains("usd_ceiling_pre_gate"));

    // Upstream under the ceiling with legs that would price
    // far over it: rung 1 wins, the gate ENTERS.
    let root = tempdir("usd-upstream-under");
    let mut h = harness(&root).await;
    set_usd(&mut h, Some(1_500_000), both_models(standard_card()));
    let prep = prep_for(&h).await;
    let mut usage = worked_example_usage();
    usage.upstream_micro_usd = Some(10);
    let client = StageClient::new(
        vec![with_usage(text_response(FINDING_JSON, "fake-model"), usage)],
        vec![],
        vec![SynthStep::Respond(text_response("Summary.", "fake-model"))],
    );
    let (result, _) = run_engine(&client, &prep, &h.tools, &inputs(&h.cfg))
        .await
        .expect("run publishes");
    assert_eq!(
        *client.verifier_calls.lock().expect("lock"),
        1,
        "rung-1 upstream under the ceiling enters the gate despite pricey legs"
    );
    assert!(result.meta.gate_ran);
}

#[tokio::test]
async fn missing_usage_note_surfaces_only_with_ceiling_set() {
    // Blind finder responses (usage absent) judge $0; with a
    // ceiling set the missing coverage is surfaced, never silent.
    let root = tempdir("usd-missing-note");
    let mut h = harness(&root).await;
    set_usd(&mut h, Some(1_500_000), both_models(standard_card()));
    let prep = prep_for(&h).await;
    let client = StageClient::new(vec![], vec![], vec![]);
    let (result, _) = run_engine(&client, &prep, &h.tools, &inputs(&h.cfg))
        .await
        .expect("run publishes");
    let degraded = result.meta.degraded_reason.as_deref().unwrap_or("");
    assert!(
        degraded.contains("missing coverage"),
        "blind responses surface while the ceiling is set: {degraded}"
    );

    // Same blindness without a ceiling: no USD note (house
    // never-silent rule is scoped to the governing ceiling).
    let root = tempdir("usd-missing-unset");
    let mut h = harness(&root).await;
    set_usd(&mut h, None, both_models(standard_card()));
    let prep = prep_for(&h).await;
    let client = StageClient::new(vec![], vec![], vec![]);
    let (result, _) = run_engine(&client, &prep, &h.tools, &inputs(&h.cfg))
        .await
        .expect("run publishes");
    let degraded = result.meta.degraded_reason.as_deref().unwrap_or("");
    assert!(
        !degraded.contains("missing coverage"),
        "no ceiling => no USD coverage note: {degraded}"
    );
    assert_eq!(
        result.meta.usd_unavailable_n, 0,
        "absent-usage rows never count unavailable"
    );
}

async fn run_rateless_case(
    label: &str,
    ceiling_micro: Option<u64>,
    pricing_lookup: bool,
    show_spend: bool,
) -> (u32, u32, Option<String>, u64) {
    // Every stage response carries usage but no card resolves,
    // so each judges $0 unavailable regardless of the flags.
    let root = tempdir(label);
    let mut h = harness(&root).await;
    set_usd(&mut h, ceiling_micro, BTreeMap::new());
    if let Some(review) = h.cfg.review.as_mut() {
        review.usd_pricing_lookup = pricing_lookup;
        review.show_spend = show_spend;
    }
    let prep = prep_for(&h).await;
    let verdict = r#"{"verdict":"confirmed","confidence":95,"rationale":"Confirmed by reread.","category_agrees":true}"#;
    let client = StageClient::new(
        vec![
            with_usage(
                text_response(FINDING_JSON, "fake-model"),
                worked_example_usage(),
            ),
            with_usage(empty_finder(), worked_example_usage()),
            with_usage(empty_finder(), worked_example_usage()),
        ],
        vec![with_usage(
            text_response(verdict, "fake-verifier"),
            worked_example_usage(),
        )],
        vec![SynthStep::Respond(with_usage(
            text_response("Summary.", "fake-model"),
            worked_example_usage(),
        ))],
    );
    let budgets = caduceus::review::engine::r#loop::LoopBudgets {
        max_tokens: 100_000_000,
        ..caduceus::review::engine::r#loop::LoopBudgets::default()
    };
    let (result, capture) = run_engine(
        &client,
        &prep,
        &h.tools,
        &inputs_with_budgets(&h.cfg, budgets),
    )
    .await
    .expect("run publishes");
    (
        result.meta.usd_unavailable_n,
        capture.usd_unavailable_n,
        result.meta.degraded_reason.clone(),
        result.meta.usd_pooled_micro,
    )
}

#[tokio::test]
async fn rateless_usage_counts_unavailable_without_degrading_by_default() {
    let (meta_n, capture_n, degraded, pooled) =
        run_rateless_case("usd-rateless-default", None, false, false).await;
    assert_eq!(pooled, 0, "rateless work judges $0");
    assert!(
        meta_n >= 3,
        "finder responses with usage but no card count unavailable: {meta_n}"
    );
    assert_eq!(
        capture_n, meta_n,
        "capture echoes the meta unavailable count"
    );
    assert!(
        degraded.is_none(),
        "default ceiling-less run stays clean PASS: {degraded:?}"
    );
    let (spend_meta_n, spend_capture_n, spend_degraded, _) =
        run_rateless_case("usd-rateless-default-spend", None, false, true).await;
    assert_eq!(
        spend_meta_n, meta_n,
        "show_spend flip does not change the unavailable count"
    );
    assert_eq!(spend_capture_n, spend_meta_n);
    assert!(
        spend_degraded.is_none(),
        "show_spend flip does not stamp a degraded note: {spend_degraded:?}"
    );
}

#[tokio::test]
async fn rateless_usage_degrades_when_pricing_lookup_on_without_ceiling() {
    let (meta_n, capture_n, degraded, pooled) =
        run_rateless_case("usd-rateless-lookup", None, true, false).await;
    assert_eq!(pooled, 0, "rateless work judges $0");
    assert!(
        meta_n >= 3,
        "finder responses with usage but no card count unavailable: {meta_n}"
    );
    assert_eq!(
        capture_n, meta_n,
        "capture echoes the meta unavailable count"
    );
    let degraded = degraded.as_deref().unwrap_or("");
    assert!(
        degraded.contains("USD pricing unavailable"),
        "lookup on stamps the rates-cause note without a ceiling: {degraded}"
    );
    assert!(
        !degraded.contains("missing coverage"),
        "usage-missing note stays ceiling-gated: {degraded}"
    );
}

#[tokio::test]
async fn rateless_usage_degrades_when_ceiling_set_with_lookup_off() {
    let (meta_n, capture_n, degraded, pooled) =
        run_rateless_case("usd-rateless-ceiling", Some(1_500_000), false, false).await;
    assert_eq!(pooled, 0, "rateless work judges $0");
    assert!(
        meta_n >= 3,
        "finder responses with usage but no card count unavailable: {meta_n}"
    );
    assert_eq!(
        capture_n, meta_n,
        "capture echoes the meta unavailable count"
    );
    let degraded = degraded.as_deref().unwrap_or("");
    assert!(
        degraded.contains("USD pricing unavailable"),
        "a set ceiling stamps the rates-cause note even with lookup off: {degraded}"
    );
}

#[tokio::test]
async fn declared_zero_rates_never_bind_or_note() {
    let root = tempdir("usd-zero-rates");
    let mut h = harness(&root).await;
    set_usd(
        &mut h,
        Some(1_000),
        both_models(UsdRates {
            input_nano: 0,
            cache_read_nano: 0,
            cache_write_nano: None,
            output_nano: 0,
            reasoning_nano: None,
            long_context: None,
            context_tiers: Vec::new(),
        }),
    );
    let prep = prep_for(&h).await;
    // Every response carries usage (all finder lanes + synth):
    // priced at $0 by configuration, so missing coverage is 0.
    let client = StageClient::new(
        vec![
            with_usage(
                text_response(FINDING_JSON, "fake-model"),
                worked_example_usage(),
            ),
            with_usage(empty_finder(), worked_example_usage()),
            with_usage(empty_finder(), worked_example_usage()),
        ],
        vec![with_usage(
            text_response(
                r#"{"verdict":"confirmed","confidence":95,"rationale":"Confirmed by reread.","category_agrees":true}"#,
                "fake-verifier",
            ),
            worked_example_usage(),
        )],
        vec![SynthStep::Respond(with_usage(
            text_response("Summary.", "fake-model"),
            worked_example_usage(),
        ))],
    );
    // Huge tier wall: three worked-example usages must not trip
    // the token tier pre-gate — only the USD governor is on trial.
    let budgets = caduceus::review::engine::r#loop::LoopBudgets {
        max_tokens: 100_000_000,
        ..caduceus::review::engine::r#loop::LoopBudgets::default()
    };
    let (result, capture) = run_engine(
        &client,
        &prep,
        &h.tools,
        &inputs_with_budgets(&h.cfg, budgets),
    )
    .await
    .expect("run publishes");
    assert_eq!(
        *client.verifier_calls.lock().expect("lock"),
        1,
        "$0-by-configuration judges $0: gate enters"
    );
    assert_eq!(
        result.meta.usd_unavailable_n, 0,
        "operator-$0 Computed responses never count unavailable"
    );
    assert_eq!(capture.usd_unavailable_n, 0);
    let degraded = result.meta.degraded_reason.as_deref().unwrap_or("");
    assert!(
        !degraded.contains("USD ceiling"),
        "declared-free work carries no missing-coverage note: {degraded}"
    );
}

#[tokio::test]
async fn usd_pre_synth_line_names_usd_when_finder_plus_verifier_cross() {
    // Finder $0.3012 under a $0.40 ceiling (gate enters);
    // verifier another $0.3012 crosses it pre-synth: synth
    // short-circuits and the template line names USD.
    let root = tempdir("usd-pre-synth");
    let mut h = harness(&root).await;
    set_usd(&mut h, Some(400_000), both_models(standard_card()));
    let prep = prep_for(&h).await;
    let verdict = r#"{"verdict":"confirmed","confidence":95,"rationale":"Confirmed by reread.","category_agrees":true}"#;
    let client = StageClient::new(
        vec![with_usage(
            text_response(FINDING_JSON, "fake-model"),
            worked_example_usage(),
        )],
        vec![with_usage(
            text_response(verdict, "fake-verifier"),
            worked_example_usage(),
        )],
        vec![SynthStep::Respond(text_response(
            "Never sent.",
            "fake-model",
        ))],
    );
    // Huge tier wall: finder+verifier countable tokens (2.1M)
    // must not trip the B0 token tier — USD is the sole binder.
    let budgets = caduceus::review::engine::r#loop::LoopBudgets {
        max_tokens: 100_000_000,
        ..caduceus::review::engine::r#loop::LoopBudgets::default()
    };
    let (result, _) = run_engine(
        &client,
        &prep,
        &h.tools,
        &inputs_with_budgets(&h.cfg, budgets),
    )
    .await
    .expect("run publishes");
    assert_eq!(
        *client.verifier_calls.lock().expect("lock"),
        1,
        "gate entered"
    );
    let summary = &result.review.as_ref().expect("review").summary;
    assert!(
        summary.contains("USD ceiling reached at standard rates."),
        "pre-synth line names the USD binder (concise, no figures): {summary}"
    );
}

#[test]
fn affordable_tokens_factors_leg_and_tier_rates() {
    // Base max(input, output) is $1.20/Mtok, but higher leg or
    // tier rates tighten the conservative pre-history conversion.
    let mut with_reasoning = standard_card();
    with_reasoning.reasoning_nano = Some(3_000_000_000); // $3.00/Mtok
    assert_eq!(
        affordable_tokens(1_500_000, &with_reasoning, 0, 0),
        500_000,
        "reasoning_nano governs when higher than base input/output"
    );

    let mut with_cache_write = standard_card();
    with_cache_write.cache_write_nano = Some(2_000_000_000); // $2.00/Mtok
    assert_eq!(
        affordable_tokens(1_000_000, &with_cache_write, 0, 0),
        500_000,
        "cache_write_nano governs when higher than base input/output"
    );

    let mut with_long_ctx = standard_card();
    with_long_ctx.long_context = Some(UsdLongContextRates {
        threshold_tokens: 200_000,
        input_nano: Some(600_000_000),
        cache_read_nano: None,
        cache_write_nano: None,
        output_nano: Some(2_400_000_000), // $2.40/Mtok
        reasoning_nano: None,
    });
    assert_eq!(
        affordable_tokens(1_200_000, &with_long_ctx, 0, 0),
        500_000,
        "long_context tier output rate governs when highest"
    );

    let mut with_tiers = standard_card();
    with_tiers.context_tiers = vec![caduceus::infra::config::UsdContextTier {
        threshold_tokens: 128_000,
        input_nano: Some(1_000_000_000),
        cache_read_nano: None,
        cache_write_nano: None,
        output_nano: Some(5_000_000_000), // $5.00/Mtok
        reasoning_nano: None,
    }];
    assert_eq!(
        affordable_tokens(1_500_000, &with_tiers, 0, 0),
        300_000,
        "context_tiers max rate governs when highest"
    );
}

#[tokio::test]
async fn finder_loop_stops_on_in_loop_usd_ceiling_before_token_wall() {
    let root = tempdir("usd-in-loop-finder");
    let mut h = harness(&root).await;
    // Ceiling $0.25 (250_000 µUSD); standard card prices
    // worked_example_usage() at $0.3012 (301_200 µUSD).
    set_usd(&mut h, Some(250_000), both_models(standard_card()));
    let prep = prep_for(&h).await;

    let tool_round = ChatResponse {
        content: None,
        tool_calls: vec![caduceus::llm::types::ToolCall {
            id: "c1".to_string(),
            name: "read_file".to_string(),
            arguments: r#"{"path":"src/main.rs"}"#.to_string(),
        }],
        raw_message: None,
        usage: Some(worked_example_usage()),
        model: "fake-model".to_string(),
        finish_reason: Some("tool_calls".to_string()),
        http_attempts: 0,
        retry_sleep_ms: 0,
    };
    let tool_round_2 = tool_round.clone();
    // Round 1 spends $0.3012 (> $0.25 ceiling) with only 1.05M tokens
    // against a 100M token wall; round 2 must NOT run and the loop
    // breaks straight to the forced-final pass.
    let client = StageClient::new(
        vec![
            tool_round,
            text_response(FINDING_JSON, "fake-model"),
            tool_round_2,
        ],
        vec![],
        vec![],
    );
    let finder_inputs = caduceus::review::engine::finder::FinderInputs {
        voice_cfg: &h.cfg,
        secret: None,
        cancel: None,
        instruction: None,
        deadline: None,
        leg_weights: caduceus::review::engine::r#loop::LegWeights::FACE,
    };
    let budgets = caduceus::review::engine::r#loop::LoopBudgets {
        max_rounds: 5,
        max_tokens: 100_000_000,
        ..caduceus::review::engine::r#loop::LoopBudgets::default()
    };
    let executor = caduceus::review::engine::tool_exec::RepoToolExecutor {
        tools: h.tools.clone(),
    };
    let pool =
        caduceus::review::engine::r#loop::FinderPool::new(0, 0, 3).with_usd_ceiling(Some(250_000));
    let outcome = caduceus::review::engine::r#loop::run_finder_loop_with(
        &client,
        "fake-model",
        &prep,
        &h.tools,
        &finder_inputs,
        budgets,
        false,
        &caduceus::review::engine::lanes::LANES[0],
        0,
        Some(&pool),
        &executor,
        None,
        None,
    )
    .await
    .expect("finder loop completes via forced-final");
    let stats = outcome.loop_stats.expect("loop stats present");
    assert_eq!(stats.rounds_run, 1, "stopped after round 1 on USD breach");
    assert!(
        outcome
            .degraded
            .as_deref()
            .unwrap_or("")
            .contains("USD budget exhausted"),
        "degraded note names USD exhaustion: {:?}",
        outcome.degraded
    );
    assert!(
        pool.usd_ceiling_exhausted(),
        "shared pool reflects the USD spend"
    );
}

#[test]
fn byok_zero_upstream_falls_back_to_rate_card() {
    let card = standard_card();
    let mut byok = worked_example_usage();
    byok.upstream_micro_usd = Some(0);
    byok.is_byok = Some(true);
    let (micro, source, _) = judge_response(Some(&byok), Some(&card));
    assert_eq!(
        micro, 301_200,
        "BYOK $0 upstream must fall back to the standard rate card"
    );
    assert_eq!(source, CostSource::Computed);

    // Non-BYOK zero upstream with positive tokens also falls back.
    byok.is_byok = Some(false);
    let (micro, source, _) = judge_response(Some(&byok), Some(&card));
    assert_eq!(micro, 301_200);
    assert_eq!(source, CostSource::Computed);
}

#[test]
fn missing_prompt_tokens_with_cache_and_total_infers_uncached_input() {
    let card = standard_card();
    let usage = TokenUsage {
        prompt_tokens: None,
        completion_tokens: Some(50_000),
        total_tokens: Some(1_050_000),
        input_uncached: None,
        cache_read: Some(200_000),
        cache_write: Some(0),
        output_visible: Some(50_000),
        reasoning: Some(0),
        legs_complete: false,
        ..Default::default()
    };
    let (micro, source, _) = judge_response(Some(&usage), Some(&card));
    // 800k uncached * $0.30 + 200k cache_read * $0.006 + 50k output * $1.20
    // = 240,000 + 1,200 + 60,000 = 301,200 µUSD (not 61,200 µUSD!)
    assert_eq!(
        micro, 301_200,
        "missing prompt_tokens must infer uncached input from total_tokens"
    );
    assert_eq!(source, CostSource::Estimated);
}

#[tokio::test]
async fn evidence_resolution_requires_diff_line_intersection() {
    let root = tempdir("evidence-diff-intersect");
    let h = harness(&root).await;
    let mut prep = prep_for(&h).await;
    // Narrow the diff hunk in src/lib.rs so only line 1 is in the diff,
    // while the file itself has multiple lines in the mirror.
    prep.changed_files[0].diff = "@@ -1,1 +1,1 @@\n+pub fn changed() {}\n".to_string();
    prep.changed_files[0].added_lines = vec![caduceus::review::engine::prep::AddedLine {
        line: 1,
        text: "pub fn changed() {}".to_string(),
    }];
    let out_of_diff_json = r#"{"findings":[{
        "severity":"warning",
        "category":"correctness",
        "confidence":85,
        "title":"Cited line outside diff",
        "body":"Points at untouched line 2.",
        "path":"src/lib.rs",
        "line":2,
        "line_end":2,
        "evidence":[{"path":"src/lib.rs","line_start":2,"line_end":2}]
    }]}"#;
    let client = StageClient::new(
        vec![text_response(out_of_diff_json, "fake-model")],
        vec![],
        vec![],
    );
    let (result, _) = run_engine(&client, &prep, &h.tools, &inputs(&h.cfg))
        .await
        .expect("run publishes");
    let review = result.review.expect("review present");
    assert!(
        review.findings.is_empty(),
        "finding citing line outside diff hunk must be dropped as unresolved: {:?}",
        review.findings
    );
}

#[tokio::test]
async fn finder_loop_bounds_usage_less_responses_with_disclosure() {
    let root = tempdir("finder-blind-bound");
    let mut h = harness(&root).await;
    set_usd(&mut h, Some(1_000_000), both_models(standard_card()));
    let prep = prep_for(&h).await;
    let blind_tool = |id: &str, pat: &str| ChatResponse {
        content: None,
        tool_calls: vec![caduceus::llm::types::ToolCall {
            id: id.to_string(),
            name: "search".to_string(),
            arguments: format!("{{\"pattern\":\"{pat}\"}}"),
        }],
        usage: None,
        model: "fake-model".to_string(),
        finish_reason: Some("tool_calls".to_string()),
        raw_message: None,
        http_attempts: 0,
        retry_sleep_ms: 0,
    };
    let client = StageClient::new(
        vec![
            blind_tool("c1", "pub"),
            blind_tool("c2", "fn"),
            blind_tool("c3", "changed"),
            blind_tool("c4", "lib"),
            blind_tool("c5", "never-reached"),
            text_response(r#"{"findings":[]}"#, "fake-model"),
        ],
        vec![],
        vec![],
    );
    let finder_inputs = caduceus::review::engine::finder::FinderInputs {
        voice_cfg: &h.cfg,
        secret: None,
        cancel: None,
        instruction: None,
        deadline: None,
        leg_weights: caduceus::review::engine::r#loop::LegWeights::FACE,
    };
    let budgets = caduceus::review::engine::r#loop::LoopBudgets {
        max_rounds: 10,
        max_tokens: 100_000,
        ..caduceus::review::engine::r#loop::LoopBudgets::default()
    };
    let executor = caduceus::review::engine::tool_exec::RepoToolExecutor {
        tools: h.tools.clone(),
    };
    let outcome = caduceus::review::engine::r#loop::run_finder_loop_with(
        &client,
        "fake-model",
        &prep,
        &h.tools,
        &finder_inputs,
        budgets,
        false,
        &caduceus::review::engine::lanes::LANES[0],
        0,
        None,
        &executor,
        None,
        None,
    )
    .await
    .expect("blind loop stops cleanly via forced-final");
    let stats = outcome.loop_stats.expect("stats");
    assert_eq!(
        stats.rounds_run,
        caduceus::review::engine::usd::MAX_BLIND_RESPONSES_WITH_USD_CEILING as u32,
        "finder loop must stop at MAX_BLIND_RESPONSES_WITH_USD_CEILING under USD ceiling"
    );
    assert!(
        outcome
            .degraded
            .as_deref()
            .unwrap_or("")
            .contains("blind responses"),
        "degraded note must disclose blind-response ceiling bound: {:?}",
        outcome.degraded
    );
}
