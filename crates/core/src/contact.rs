//! The signature a payer checks before it names a payment request's sender.
//!
//! A wallet's contact card carries the x-only public key of
//! [`IDSeed::contact_key`](crate::resource::id::IDSeed::contact_key), and a
//! request it sends a contact is signed by that key over [`request_message`]
//! of the request's own encoding (`glass_wallet::request`). A payer names a
//! request's sender only when it is signed by the key on a card it saved.

use secp256k1::{Message, SECP256K1};

use crate::claim::sigil::Signature;
use crate::hash::hash_bytes;
use crate::resource::id::{PrivateKey, PublicKey, tag};

/// The BIP340 message a payment request sent to a contact is signed over:
///
/// ```text
/// H(0x0c ‖ request)
/// ```
///
/// `request` the request's bech32m text without its signature.
pub fn request_message(request: &[u8]) -> Message {
    let mut preimage = Vec::with_capacity(1 + request.len());
    preimage.push(tag::REQUEST_MESSAGE);
    preimage.extend_from_slice(request);
    Message::from_digest(hash_bytes(&preimage))
}

/// Sign `request` with a contact key.
pub fn sign_request(key: &PrivateKey, request: &[u8]) -> Signature {
    Signature(SECP256K1.sign_schnorr_no_aux_rand(&request_message(request), &key.keypair()))
}

/// Whether `signature` is `key`'s over `request`.
pub fn verify_request(key: &PublicKey, request: &[u8], signature: &Signature) -> bool {
    SECP256K1
        .verify_schnorr(&signature.0, &request_message(request), &key.0)
        .is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::resource::id::IDSeed;

    #[test]
    fn a_request_signature_binds_key_and_request() {
        let key = IDSeed([7; 32]).contact_key();
        let public = key.derive_pubkey();
        let signature = sign_request(&key, b"request");
        assert!(verify_request(&public, b"request", &signature));
        assert!(!verify_request(&public, b"other", &signature));
        let other = IDSeed([8; 32]).contact_key().derive_pubkey();
        assert!(!verify_request(&other, b"request", &signature));
    }

    /// The message is protocol format: every payer recomputes it.
    #[test]
    fn the_request_message_is_pinned() {
        assert_eq!(
            hex::encode(request_message(b"request").as_ref()),
            "5a875bf03e6cdd9e797e2c1770024e53d7fa2d4080996fdfc1fa263d7f77d958"
        );
    }
}
