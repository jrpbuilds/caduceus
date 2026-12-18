//! Runtime-generated throwaway RSA key for GitHub App tests.
//!
//! No key material lives in the tree (private-key scanners flag
//! committed PEMs, and a committed test key teaches bad habits):
//! the key is generated fresh per test process and exists only
//! in memory, protecting nothing.

#![allow(dead_code)] // shared toolbox; see mod.rs module policy

use std::sync::OnceLock;

/// A freshly generated 2048-bit RSA private key in PEM form,
/// generated once per process and cached for reuse.
pub fn test_private_key_pem() -> &'static str {
    static KEY: OnceLock<String> = OnceLock::new();
    KEY.get_or_init(|| {
        use rsa::pkcs8::{EncodePrivateKey, LineEnding};
        let mut rng = getrandom::SysRng;
        rsa::PrivateKey::new(&mut rng, 2048)
            .expect("test key generates")
            .to_pkcs8_pem(LineEnding::LF)
            .expect("test key encodes as PEM")
            .to_string()
    })
}
