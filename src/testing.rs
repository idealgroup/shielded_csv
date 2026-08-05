//! Shared `#[cfg(test)]` fixtures, so the crate's unit tests don't each
//! re-declare the same helpers.

use secp256k1::SecretKey;

use crate::claim::sigil::{AccountStateCommitment, Sigil};
use crate::ledger::ValidatorKey;
use crate::resource::id::IDSeed;

/// A distinct, validly-signed [`Sigil`] for `i`: a deterministic key derived
/// from `i`, signing a dummy account-state commitment. The common fixture
/// across the crate's unit tests.
pub fn sigil(i: u128) -> Sigil {
    let mut bytes = [0u8; 32];
    bytes[..16].copy_from_slice(&i.to_le_bytes());
    IDSeed(bytes)
        .derive_privkey()
        .sign_account_state(&AccountStateCommitment::dummy(i))
}

/// A deterministic [`ValidatorKey`] from a single seed byte.
pub fn validator_key(byte: u8) -> ValidatorKey {
    ValidatorKey::new(SecretKey::from_slice(&[byte; 32]).unwrap())
}

/// Serve `router` on an ephemeral local port and return its base URL. Spawns a
/// background task for the lifetime of the test process.
pub async fn spawn_router(router: axum::Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    format!("http://{addr}")
}
