//! Typed GitHub API surface. `Client`, repositories endpoint, issues
//! endpoint, and ETag-aware conditional GET are owned here.
//!
//! Every outbound mutation that posts a comment, a pull-request
//! title, or a pull-request body MUST route through
//! [`check_voice_or_error`] first. The validator is the single
//! entry point for the public-voice rule; nothing else in the
//! crate bypasses it.

// Submodule declarations and re-exports.

pub mod app_provider;
pub mod auth;
pub mod cache;
pub mod client_core;
pub mod client_http;
pub mod client_identity;
pub mod client_mutations;
pub mod http_helpers;
pub mod rate_limit;
pub mod response;
pub mod voice;

pub use app_provider::*;
pub use auth::*;
pub use cache::*;
pub use client_core::*;
pub use http_helpers::*;
pub use rate_limit::*;
pub use response::*;
pub use voice::*;
