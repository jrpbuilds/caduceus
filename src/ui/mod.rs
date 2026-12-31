//! Shared "Rule & Rail" non-TUI terminal rendering system.
//!
//! Centralizes stream capability detection, strict ANSI-16 theming, control-char
//! and OSC 8 sanitization, ANSI/Unicode width measurement, layout primitives,
//! structured error rendering, and pretty JSON log formatting. Machine-readable
//! (`--json`, `--generate-man`) and piped plain surfaces bypass ANSI styling.

pub mod caps;
pub mod error;
pub mod format;
pub mod layout;
pub mod logs;
pub mod measure;
pub mod sanitize;
pub mod theme;

pub use caps::{ColorChoice, EnvSnapshot, LayoutMode, StreamCaps, TermCaps};
pub use theme::{cli_styles, Glyphs, Theme};
