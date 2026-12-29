//! Parallel finder lanes: the exclusive category
//! partition, per-lane focus text, and the per-lane keep-cap.
//!
//! The partition is exhaustive and exclusive: every
//! [`Category`] is homed in exactly one lane, mapped by the
//! exhaustive match in [`lane_for`] (no catch-all — a future
//! variant fails to compile until homed). Enforcement is
//! daemon-side in candidate conversion
//! (`off_lane_category` drops), never prompt-only.
//!
//! Cap derivation (signed tuple, single-sourced in
//! `review/mod.rs`): 3 lanes × [`MAX_FINDINGS_PER_LANE`] (25)
//! LLM findings + 25 static = 100 = `MAX_FINDINGS`. A
//! lane-count or cap change moves the whole tuple together.

use crate::review::Category;

/// Per-lane keep-cap in conversion. The merged 100 truncate
/// stays dedupe-side.
pub const MAX_FINDINGS_PER_LANE: usize = 25;

/// One finder lane: identity (`id` is stamped verbatim as
/// `source_finder` on every row the lane produces), the
/// category slice it owns, and its trusted-zone focus text.
#[derive(Debug)]
pub struct LaneDef {
    pub id: &'static str,
    pub categories: &'static [Category],
    pub focus_markdown: &'static str,
}

// Focus text is derived, not authored: each lane's const
// restates verbatim the category glosses for its categories
// from the core finder pack (`src/review/packs/core_finder.md`,
// "Categories" section), so lane focus never drifts from the
// pack's own definitions.

pub const CORRECTNESS_LANE: LaneDef = LaneDef {
    id: "core/correctness",
    categories: &[Category::Correctness, Category::Tests, Category::Other],
    focus_markdown: "\
- `correctness` — wrong behaviour, crashes, or broken logic.
- `tests` — untested risk on a changed path: a specific failure or
  regression scenario whose missing check is evident in the shown diff
  or test suite (omit generic coverage requests).
- `other` — real defects that fit none of the above.",
};

pub const SECURITY_LANE: LaneDef = LaneDef {
    id: "core/security",
    categories: &[Category::Security],
    focus_markdown: "\
- `security` — injection, auth bypass, secret exposure, unsafe handling of untrusted input.",
};

pub const PERFORMANCE_LANE: LaneDef = LaneDef {
    id: "core/performance",
    categories: &[
        Category::Performance,
        Category::ApiCompat,
        Category::Style,
        Category::Docs,
    ],
    focus_markdown: "\
- `performance` — regressions, unbounded work, resource leaks on changed paths.
- `api_compat` — breaks or risks breaking an existing public contract (signatures, wire formats, persisted state).
- `style` — omit purely cosmetic findings (naming, formatting, DRY,
  idiom, or comment preferences); if changed code has a real defect
  in one of your lane's categories, report it under that category instead.
- `docs` — documentation that contradicts changed behaviour and would
  mislead a user, caller, or operator into a concrete mistake (omit
  wording polish, stale internal comments, or missing examples).",
};

/// All lanes, in fan-out and merge order (lane-definition
/// order — never completion order). Count is always
/// `LANES.len()`.
pub const LANES: &[LaneDef] = &[CORRECTNESS_LANE, SECURITY_LANE, PERFORMANCE_LANE];

/// The lane owning `category`. Exhaustive by construction:
/// adding a `Category` variant is a compile error here until
/// the variant is homed.
pub fn lane_for(category: Category) -> &'static LaneDef {
    match category {
        Category::Correctness | Category::Tests | Category::Other => &CORRECTNESS_LANE,
        Category::Security => &SECURITY_LANE,
        Category::Performance | Category::ApiCompat | Category::Style | Category::Docs => {
            &PERFORMANCE_LANE
        }
    }
}

/// Why a lane never launched. `TokenCeiling` still has no
/// producer: lanes launch concurrently (the semaphore
/// admits every lane, `permits == LANES.len()`), so
/// review spend at lane launch is ~0 and a skip would
/// never fire — concurrent launch rejected the shared ceiling
/// cell such a check would have read. The review ceiling
/// instead caps each lane's token wall at construction
/// and binds at the pre-gate/pre-synth launch points in
/// `mod.rs`. The variant and its stratum string ship so
/// a future sequential launch queue needs no
/// capture-shape change; the deferral and its flip
/// evidence are recorded alongside the deferral.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LaneSkip {
    Deadline,
    TokenCeiling,
}

impl LaneSkip {
    /// Capture stratum string for the skip.
    pub const fn as_str(self) -> &'static str {
        match self {
            LaneSkip::Deadline => "skipped_deadline",
            LaneSkip::TokenCeiling => "skipped_token_ceiling",
        }
    }
}
