//! Phase 0.5 pack registry: core-only registration and
//! deterministic selection, pack asset sanity, and the pin that
//! the legacy prompt path stays unwired in Phase 0.

use caduceus::github::pr::PullRequestDetail;
use caduceus::review::packs::{all_packs, select_packs, ALL_PACKS, CORE_PACK};
use caduceus::review::{RepositoryId, ReviewTarget};
use caduceus::worker::review_prompt::{
    build_review_prompt, ReviewPromptInput, ReviewPromptOutcome,
};

fn target(owner: &str, repo: &str) -> ReviewTarget {
    ReviewTarget {
        repository: RepositoryId {
            owner: owner.to_string(),
            repo: repo.to_string(),
        },
        pull_request: 42,
        head_sha: "a".repeat(40),
        base_sha: "b".repeat(40),
        base_ref: "main".to_string(),
        merge_base: "c".repeat(40),
    }
}

#[test]
fn all_packs_is_exactly_core() {
    assert_eq!(all_packs(), &[CORE_PACK]);
    assert_eq!(ALL_PACKS, &[CORE_PACK]);
    assert_eq!(CORE_PACK.id, "core");
}

#[test]
fn select_packs_is_deterministic_core_only_for_any_target() {
    let targets = [
        target("octocat", "hello-world"),
        target("someone-fork", "forked-thing"),
    ];
    for t in &targets {
        let first = select_packs(t);
        let second = select_packs(t);
        assert_eq!(first, second);
        assert_eq!(first, vec![&CORE_PACK]);
        for pack in &first {
            assert!(all_packs().contains(pack));
        }
    }
}

#[test]
fn pack_assets_carry_required_markers() {
    let finder = CORE_PACK.finder_markdown;
    let verifier = CORE_PACK.verifier_markdown;
    assert!(!finder.trim().is_empty());
    assert!(!verifier.trim().is_empty());

    assert!(finder.contains("blocking"), "finder rubric");
    for category in [
        "correctness",
        "security",
        "performance",
        "api_compat",
        "tests",
        "docs",
        "style",
        "other",
    ] {
        assert!(finder.contains(category), "finder categories: {category}");
    }
    for outcome in ["confirmed", "refuted", "uncertain"] {
        assert!(verifier.contains(outcome), "verifier outcomes: {outcome}");
    }
}

#[test]
fn legacy_prompt_path_does_not_include_pack_text() {
    let t = target("octocat", "hello-world");
    let pr = PullRequestDetail {
        number: Some(42),
        title: Some("Add feature X".to_string()),
        body: Some("Please review.".to_string()),
        draft: false,
        author: Some("octocat".to_string()),
        state: Some("open".to_string()),
        merged: Some(false),
        merged_at: None,
        base: None,
        head: None,
    };
    let input = ReviewPromptInput {
        target: &t,
        pr: &pr,
        diff: "diff-content",
        repo_context: "",
        discussion: "",
        worker_instruction: "",
    };
    let prompt = match build_review_prompt(&input).expect("prompt builds") {
        ReviewPromptOutcome::Bounded { prompt } => prompt,
        ReviewPromptOutcome::Oversized { .. } => panic!("expected Bounded"),
    };
    let first_heading = CORE_PACK
        .finder_markdown
        .lines()
        .next()
        .expect("finder pack has a first line");
    assert!(
        !prompt.contains(first_heading),
        "pack text leaked into the legacy prompt path"
    );
}
