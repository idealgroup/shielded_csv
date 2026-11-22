//! The signature a courier checks before it replaces an account's backup.
//!
//! A wallet keeps one encrypted backup of its account at a courier, named by
//! the x-only public key of [`IDSeed::backup_key`](crate::resource::id::IDSeed::backup_key).
//! Each upload names the backup it replaces by [`backup_digest`] (32 zero
//! bytes for the first) and is signed by that key over [`backup_message`],
//! which also covers the new backup's digest and the courier's origin; the
//! courier stores it only when the signature verifies and the named backup is
//! the one it holds. The previous digest keeps an older signed upload from
//! being replayed over a newer one, and the new digest keeps whoever relays
//! the upload from changing its contents.

use bitcoin::hashes::{Hash, sha256};

use crate::claim::sigil::Signature;
use crate::courier::{TAG_BACKUP, push_prefixed, sign, tagged_hash, verify};
use crate::resource::id::{PrivateKey, PublicKey};

/// The digest a backup is named by: its SHA-256.
pub fn backup_digest(backup: &[u8]) -> [u8; 32] {
    sha256::Hash::hash(backup).to_byte_array()
}

/// What a backup upload is signed over:
///
/// ```text
/// H_bak(len ‖ origin ‖ d_old ‖ d_new)
/// ```
///
/// the courier's origin, the digest of the backup it replaces and that of the
/// new backup.
pub fn backup_message(origin: &str, previous: &[u8; 32], backup: &[u8]) -> [u8; 32] {
    let mut preimage = Vec::new();
    push_prefixed(&mut preimage, origin.as_bytes());
    preimage.extend_from_slice(previous);
    preimage.extend_from_slice(&backup_digest(backup));
    tagged_hash(TAG_BACKUP, &preimage)
}

/// Sign `backup` as the replacement, at the courier at `origin`, of the backup
/// whose digest is `previous`.
pub fn sign_backup(
    key: &PrivateKey,
    origin: &str,
    previous: &[u8; 32],
    backup: &[u8],
) -> Signature {
    sign(key, &backup_message(origin, previous, backup))
}

/// Whether `signature` is `key`'s for `backup` replacing `previous` at the
/// courier at `origin`.
pub fn verify_backup(
    key: &PublicKey,
    origin: &str,
    previous: &[u8; 32],
    backup: &[u8],
    signature: &Signature,
) -> bool {
    verify(key, &backup_message(origin, previous, backup), signature)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::resource::id::IDSeed;

    const ORIGIN: &str = "https://c.example";

    #[test]
    fn a_backup_signature_binds_origin_previous_and_contents() {
        let key = IDSeed([7; 32]).backup_key();
        let public = key.derive_pubkey();
        let zero = [0u8; 32];
        let signature = sign_backup(&key, ORIGIN, &zero, b"backup");
        assert!(verify_backup(&public, ORIGIN, &zero, b"backup", &signature));
        assert!(!verify_backup(
            &public,
            "https://d.example",
            &zero,
            b"backup",
            &signature
        ));
        assert!(!verify_backup(
            &public, ORIGIN, &[1; 32], b"backup", &signature
        ));
        assert!(!verify_backup(&public, ORIGIN, &zero, b"other", &signature));
        let other = IDSeed([8; 32]).backup_key().derive_pubkey();
        assert!(!verify_backup(&other, ORIGIN, &zero, b"backup", &signature));
    }
}
