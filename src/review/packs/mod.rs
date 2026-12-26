//! Prompt packs: trusted-zone instruction assets for the
//! in-process engine. The registry ships the core pack only;
//! further packs are evidence-driven.
//!
//! Rendering contract (enforced by engine prompt assembly,
//! documented here so pack content is written against it):
//! - Packs render in the TRUSTED zone (daemon-authored, like the
//!   operator instruction), never in the untrusted diff/discussion zone.
//! - The output-schema section always renders AFTER the packs.
//! - Pack selection is a pure daemon-side function of frozen facts
//!   (target/config), never an LLM choice and never PR-head content.
//!
//! Packs are compile-time embedded markdown (`include_str!`) under
//! `src/review/packs/` — no new top-level directory (AGENTS.md).
//! The legacy `review_prompt.rs` path renders no pack text.

/// One prompt pack: finder instructions plus verifier instructions.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PackDef {
    pub id: &'static str,
    pub finder_markdown: &'static str,
    pub verifier_markdown: &'static str,
}

/// Rubric pack version: the `u32` stamped into
/// `RunMetaV3.rubric_version` iff the engine gate was entered
/// (absent otherwise). Human rendering is `"v1"`; the wire type
/// is never a string.
pub const RUBRIC_VERSION: u32 = 1;

/// The core pack — always selected.
pub const CORE_PACK: PackDef = PackDef {
    id: "core",
    finder_markdown: include_str!("core_finder.md"),
    verifier_markdown: include_str!("core_verifier.md"),
};
