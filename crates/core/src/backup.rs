//! The signature a courier checks before it replaces an account's backup.
//!
//! A wallet keeps one encrypted backup of its account at a courier, named by
//! the x-only public key of [`IDSeed::backup_key`](crate::resource::id::IDSeed::backup_key).
//! Each upload names the backup it replaces by hash ([`ZERO_DIGEST`](crate::hash::ZERO_DIGEST)
//! for the first) and is signed by that key over [`backup_message`]; the
//! courier stores it only when the signature verifies and the named backup is
//! the one it holds. Anyone can read a backup, so the previous hash is what
//! keeps an older signed upload from being replayed over a newer one.

use secp256k1::{Message, SECP256K1};

use crate::claim::sigil::Signature;
use crate::hash::{Digest, hash_bytes};
use crate::resource::id::{PrivateKey, PublicKey, tag};

/// The BIP340 message a backup upload is signed over:
///
/// ```text
/// H(0x0a ‖ key ‖ previous ‖ H(backup))   // 1 + 3 × 32 bytes
/// ```
///
/// the backup's key, the hash of the backup it replaces, and its own hash
/// ([`hash_bytes`] of the stored bytes).
pub fn backup_message(key: &PublicKey, previous: &Digest, backup: &[u8]) -> Message {
    let mut preimage = [0u8; 97];
    preimage[0] = tag::BACKUP_MESSAGE;
    preimage[1..33].copy_from_slice(&key.to_bytes());
    preimage[33..65].copy_from_slice(previous);
    preimage[65..].copy_from_slice(&hash_bytes(backup));
    Message::from_digest(hash_bytes(&preimage))
}

/// Sign `backup` as the replacement of the backup hashing to `previous`.
pub fn sign_backup(key: &PrivateKey, previous: &Digest, backup: &[u8]) -> Signature {
    let message = backup_message(&key.derive_pubkey(), previous, backup);
    Signature(SECP256K1.sign_schnorr_no_aux_rand(&message, &key.keypair()))
}

/// Whether `signature` is `key`'s for `backup` replacing `previous`.
pub fn verify_backup(
    key: &PublicKey,
    previous: &Digest,
    backup: &[u8],
    signature: &Signature,
) -> bool {
    SECP256K1
        .verify_schnorr(&signature.0, &backup_message(key, previous, backup), &key.0)
        .is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hash::ZERO_DIGEST;
    use crate::resource::id::IDSeed;

    #[test]
    fn a_backup_signature_binds_key_previous_and_contents() {
        let key = IDSeed([7; 32]).backup_key();
        let public = key.derive_pubkey();
        let signature = sign_backup(&key, &ZERO_DIGEST, b"backup");
        assert!(verify_backup(&public, &ZERO_DIGEST, b"backup", &signature));
        assert!(!verify_backup(&public, &[1; 32], b"backup", &signature));
        assert!(!verify_backup(&public, &ZERO_DIGEST, b"other", &signature));
        let other = IDSeed([8; 32]).backup_key().derive_pubkey();
        assert!(!verify_backup(&other, &ZERO_DIGEST, b"backup", &signature));
    }
}
