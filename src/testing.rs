//! Shared `#[cfg(test)]` fixtures, so the crate's unit tests don't each
//! re-declare the same helpers.

use crate::claim::sigil::{AccountStateCommitment, Sigil};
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
