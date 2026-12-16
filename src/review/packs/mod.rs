//! Prompt packs: trusted-zone instruction assets for the 3.0
//! in-process engine. Phase 0 ships the registry + core pack only;
//! selection is deterministic core-only (R46: core + PHP/Laravel in
//! 3.0.0; further packs are evidence-driven, Phase 7).
//!
//! Rendering contract (enforced by Phase 1 engine prompt assembly,
//! documented here so 0.5 content is written against it):
//! - Packs render in the TRUSTED zone (daemon-authored, like the
//!   operator instruction), never in the untrusted diff/discussion zone.
//! - The output-schema section always renders AFTER the packs.
//! - Pack selection is a pure daemon-side function of frozen facts
//!   (target/config), never an LLM choice and never PR-head content.
//!
//! Packs are compile-time embedded markdown (`include_str!`) under
//! `src/review/packs/` — no new top-level directory (AGENTS.md).
//! The legacy `review_prompt.rs` path is untouched in Phase 0.

/// One prompt pack: finder instructions plus verifier instructions.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PackDef {
    pub id: &'static str,
    pub finder_markdown: &'static str,
    pub verifier_markdown: &'static str,
}

/// Rubric pack version (Phase 2 §1.3): the `u32` stamped into
/// `RunMetaV3.rubric_version` once the 2.1 gate PR lands pack v1
/// prose and first emission. Human rendering is `"v1"`; the wire
/// type is never a string. Schema-PR-era writers stamp `None`.
pub const RUBRIC_VERSION: u32 = 1;

/// The core pack — always selected in Phase 0.
pub const CORE_PACK: PackDef = PackDef {
    id: "core",
    finder_markdown: include_str!("core_finder.md"),
    verifier_markdown: include_str!("core_verifier.md"),
};

/// Every registered pack, in registration order.
pub const ALL_PACKS: &[PackDef] = &[CORE_PACK];

/// Every registered pack, in registration order.
pub fn all_packs() -> &'static [PackDef] {
    ALL_PACKS
}

/// Deterministic selection. Phase 0: core only, for any target.
/// (Phase 1+ triage extends this over frozen prep facts; the
/// signature — target in, ordered pack slice out — is the contract.)
pub fn select_packs(_target: &crate::review::ReviewTarget) -> Vec<&'static PackDef> {
    vec![&CORE_PACK]
}
