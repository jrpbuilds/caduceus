//! Release binary fixture.
//!
//! Provides a [`ReleaseBinary`] helper that locates the `caduceus`
//! binary (either from `CARGO_BIN_EXE_caduceus` or by walking up
//! from `current_exe()`) and computes its SHA-256 digest. (The
//! `__worker-supervisor` launcher died with the supervisor in
//! P6-4; locate/hash remain for fixture self-tests.)
//!
//! The contract surface from `CONTRACTS.md`:
//!
//! * **CI-002** — fixtures MUST be hermetic and MUST NOT require
//!   production credentials. `ReleaseBinary` never reads a token
//!   and only accesses the local filesystem.
//! * **CI-004** — locate returns the same binary that ships in
//!   production.

// Module-level allow retained per #623 item-3 decision
// (2026-12-18): shared fixture compiled into multiple test
// binaries; items unused in a given binary are normal. See
// `tests/fixtures/mod.rs` for the standing policy.
#![allow(dead_code)]

use std::path::{Path, PathBuf};

/// Locates the `caduceus` binary and computes its SHA-256 hash.
pub struct ReleaseBinary;

impl ReleaseBinary {
    /// Locate the `caduceus` binary.
    ///
    /// First checks `std::env::var("CARGO_BIN_EXE_caduceus")` —
    /// cargo sets this for integration test binaries. Falls back
    /// to walking up from `current_exe()`.
    pub fn locate() -> PathBuf {
        if let Ok(path) = std::env::var("CARGO_BIN_EXE_caduceus") {
            let pb = PathBuf::from(path);
            if pb.is_file() {
                return pb;
            }
        }
        // Fallback: walk up from current_exe()
        let mut here = std::env::current_exe().expect("current_exe");
        loop {
            if here.join("caduceus").is_file() {
                return here.join("caduceus");
            }
            if !here.pop() {
                panic!("could not find caduceus binary in target/debug");
            }
        }
    }

    /// Compute the SHA-256 hex digest of the file at `path`.
    pub fn sha256(path: &Path) -> String {
        use sha2::Digest;
        let data = std::fs::read(path).expect("read binary for sha256");
        let hash = sha2::Sha256::digest(&data);
        hex::encode(hash)
    }
}
