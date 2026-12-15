//! Phase 1 in-daemon static review engine (spec
//! `docs/architecture/caduceus-3.md` Phase 1).
//!
//! The engine runs finder-only over a daemon-built prep bundle:
//! prep (this module's `prep`) + the deterministic static lane
//! (`static_analysis`) feed one LLM finder (`finder`, with the
//! budgeted tool loop in `loop` over `tools`), evidence resolves
//! against the mirror (`RepoTools`), findings dedupe (`dedupe`),
//! and the result is a `ReviewResultV2` the finalizer publishes
//! through the v2 sticky renderer. No verifier, gate, or synthesis
//! model runs in Phase 1 — verdicts are daemon-derived and the
//! summary is a template.

pub mod dedupe;
pub mod prep;
pub mod static_analysis;
pub mod tools;
