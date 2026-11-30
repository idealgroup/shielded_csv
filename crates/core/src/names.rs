//! What a wallet signs with a **name key** at a names service.
//!
//! A wallet's name key ([`IDSeed::name_key`](crate::resource::id::IDSeed::name_key),
//! one per X account, a derivation of its own) is the key a names service
//! binds that account to. It signs two things, both over [`names_message`]:
//! the calls the wallet makes as that name, and each payment request of the
//! bundles it uploads there. A payment request is itself signed by the key of
//! the address it pays (the wallet crate's `request`), which says nothing of
//! whose handle the address is for: the name key's signature over the
//! request's text is what a payer checks against the key its lookup returned.
//!
//! The message has a tag of its own, so that no other signature of the
//! protocol can stand for one, and holds for one network alone
//! ([`NetworkId`]).

use crate::claim::sigil::Signature;
use crate::courier::{sign, verify};
use crate::hash::hash;
use crate::parameters::NetworkId;
use crate::resource::id::{PrivateKey, PublicKey, tag};

/// The BIP340 message a wallet signs with its name key for a names service
/// of `network`:
///
/// ```text
/// H(0x18 ‖ network ‖ statement)   // 1 + 32 + len(statement) bytes
/// ```
///
/// `network` the identity of the network the signing wallet is on
/// ([`NetworkId`]), and `statement` the canonical text signed, which the
/// wallet crate's `names` module writes: for a call, what is asked, of which
/// handle, when, and the call's arguments; for a bundle's payment request,
/// that it is one and the request. The identity is what keeps a signature
/// made by a wallet of one network from being taken by the names service of
/// another, whose addresses and escrow accounts that wallet cannot use.
pub fn names_message(network: &NetworkId, statement: &[u8]) -> [u8; 32] {
    hash(tag::NAMES_MESSAGE, &[&network.0, statement])
}

/// Sign `statement` with a name key, for `network`.
pub fn sign_names(key: &PrivateKey, network: &NetworkId, statement: &[u8]) -> Signature {
    sign(key, &names_message(network, statement))
}

/// Whether `signature` is `key`'s over `statement` for `network`.
pub fn verify_names(
    key: &PublicKey,
    network: &NetworkId,
    statement: &[u8],
    signature: &Signature,
) -> bool {
    verify(key, &names_message(network, statement), signature)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::resource::id::IDSeed;

    #[test]
    fn a_names_signature_binds_key_and_statement() {
        let key = IDSeed([7; 32]).name_key("7");
        let public = key.derive_pubkey();
        let network = NetworkId::unbound();
        let signature = sign_names(&key, &network, b"statement");
        assert!(verify_names(&public, &network, b"statement", &signature));
        assert!(!verify_names(&public, &network, b"other", &signature));
        let other = IDSeed([8; 32]).name_key("7").derive_pubkey();
        assert!(!verify_names(&other, &network, b"statement", &signature));
    }

    /// A signature over the bare statement, as a request or mailbox
    /// signature is made, is not a names signature, nor the reverse.
    #[test]
    fn a_names_signature_is_no_plain_signature() {
        let key = IDSeed([7; 32]).name_key("7");
        let public = key.derive_pubkey();
        let network = NetworkId::unbound();
        let digest = hash(crate::hash::Untagged, &[b"statement"]);
        let signature = sign_names(&key, &network, b"statement");
        assert!(!verify(&public, &digest, &signature));
        assert!(!verify_names(
            &public,
            &network,
            b"statement",
            &sign(&key, &digest)
        ));
    }

    /// A signature made for one network verifies for no other, the unbound
    /// identity of tests included.
    #[test]
    fn a_names_signature_holds_on_its_own_network_alone() {
        let key = IDSeed([7; 32]).name_key("7");
        let public = key.derive_pubkey();
        let a = NetworkId([1; 32]);
        let b = NetworkId([2; 32]);
        let signature = sign_names(&key, &a, b"statement");
        assert!(verify_names(&public, &a, b"statement", &signature));
        assert!(!verify_names(&public, &b, b"statement", &signature));
        assert!(!verify_names(
            &public,
            &NetworkId::unbound(),
            b"statement",
            &signature
        ));
        let unbound = sign_names(&key, &NetworkId::unbound(), b"statement");
        assert!(!verify_names(&public, &a, b"statement", &unbound));
    }

    /// Every names service and payer recomputes it.
    #[test]
    fn the_names_message_is_pinned() {
        assert_eq!(
            hex::encode(names_message(&NetworkId([0x2c; 32]), b"statement")),
            "af7693eb4f49478e9bddb6d7d54ea5fb5976148530b0a445b7adf4119cd65abd"
        );
    }
}
