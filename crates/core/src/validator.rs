//! Root attestation: the permissioned iteration's stand-in for consensus.
//!
//! A [`ValidatorKey`] signs [`StateRoot`]s and a client pins its public key.
//! Nothing else in the system carries a validator signature: proofs served by
//! a vRPC or an archive are hash-only and name the root they verify under,
//! and a client asks a validator to attest that exact root
//! ([`ValidatorKey::attest`]) before relying on it. What the rest of the
//! system sees of that check is an [`AttestedRoot`]. Everything that exists
//! only because roots are signed lives here, so the permissionless direction
//! replaces this module with a chain-state proof and leaves the proof
//! services' messages unchanged.

use secp256k1::{Keypair, Message, SECP256K1, SecretKey, XOnlyPublicKey, schnorr};
use serde::{Deserialize, Serialize};

use crate::claim::sigil::{Bundle, Sigil, Signature, bundle_signing_message, receipt_message};
use crate::hash::hash_bytes;
use crate::ledger::{Ledger, SigilStore, StateRoot};
use crate::parameters::Consensus;
use crate::resource::id::{PublicKey, tag};

/// The BIP340 message a validator signs to attest `root`.
fn signing_message(root: &StateRoot) -> Message {
    Message::from_digest(root.digest())
}

/// The BIP340 message a validator signs for a block it sequenced, under
/// validator sequencing: the tagged hash
///
/// ```text
/// H(0x12 ‖ version_le32 ‖ ordinal_le64 ‖ bundle_message ‖ root)   // 1 + 4 + 8 + 32 + 32 = 77 bytes
/// ```
///
/// under [`tag::BLOCK_MESSAGE`], where `version` is the consensus version
/// of the validator's network, `bundle_message` is the digest the block's
/// publisher signed its bundle over ([`bundle_signing_message`]) and `root`
/// is the ledger root right after the block. **Protocol format.**
///
/// It is the validator's whole statement about the block: its network, its
/// place in the history, its sigils and their publisher, and the root they
/// lead to. The version is there because a network is its consensus
/// version: one restarted under a new version keeps its keys, marker and
/// scan start height, so the batches of the network before it are in its
/// scan range. Signed for another version, none of their blocks verifies,
/// and a fresh ledger cannot take up the old history.
/// Everything in it travels with the block in a batch, so a node checks the
/// signature as it reads the block, before it has the blocks ahead of it.
/// The ordinal a batch states is then the validator's word, not the
/// poster's: a copy of a block under another ordinal fails here.
///
/// The same key signs roots and receipts. A root signature is over an MMR
/// root, the `hash_bytes` of 41 bytes, and a receipt over the `hash_bytes`
/// of 193; this message hashes 77 under a tag of its own, so none passes
/// for another short of a hash collision.
fn block_message(version: u32, ordinal: u64, bundle: &Bundle, root: &StateRoot) -> Message {
    let mut preimage = [0u8; 77];
    preimage[0] = tag::BLOCK_MESSAGE;
    preimage[1..5].copy_from_slice(&version.to_le_bytes());
    preimage[5..13].copy_from_slice(&ordinal.to_le_bytes());
    preimage[13..45]
        .copy_from_slice(bundle_signing_message(&bundle.publisher, &bundle.sigils).as_ref());
    preimage[45..].copy_from_slice(&root.digest());
    Message::from_digest(hash_bytes(&preimage))
}

/// Whether `signature` is `validator`'s over the block at `ordinal` holding
/// `bundle` and reaching `root`, on a network of consensus version `version`
/// ([`ValidatorKey::sign_block`]).
pub fn verify_block(
    validator: &XOnlyPublicKey,
    version: u32,
    ordinal: u64,
    bundle: &Bundle,
    root: &StateRoot,
    signature: &schnorr::Signature,
) -> bool {
    SECP256K1
        .verify_schnorr(
            signature,
            &block_message(version, ordinal, bundle, root),
            validator,
        )
        .is_ok()
}

/// A validator's key for attesting [`StateRoot`]s (the permissioned iteration:
/// the validator signs each root it publishes; the permissionless direction
/// replaces the signature with a chain-state proof).
#[derive(Clone)]
pub struct ValidatorKey(Keypair);

impl ValidatorKey {
    pub fn new(secret: SecretKey) -> Self {
        Self(Keypair::from_secret_key(SECP256K1, &secret))
    }

    /// The validator's x-only public key — the identity a client pins a
    /// [`SignedRoot`] against.
    pub fn public(&self) -> XOnlyPublicKey {
        XOnlyPublicKey::from_keypair(&self.0).0
    }

    /// Sign `root` only if `ledger` has had it: the current root or an
    /// earlier one in its history. `None` for any other root, so a signature
    /// states that the validator's own ledger passed through `root`, not
    /// that `root` is its tip.
    pub fn attest<S: SigilStore>(
        &self,
        ledger: &Ledger<S>,
        root: &StateRoot,
    ) -> Option<SignedRoot> {
        ledger
            .history_leaf_count_of(&root.digest())
            .map(|_| self.sign(*root))
    }

    /// Sign the receipt that preconfirms `sigil` under validator sequencing:
    /// the promise that consensus will accept it. The caller signs only a
    /// sigil it has admitted, one it checked would be accepted in the next
    /// block. Verified with [`verify_receipt`](crate::claim::sigil::verify_receipt)
    /// against this key.
    ///
    /// The same key signs roots, so a receipt must never pass for a signed
    /// root. A nonempty MMR root is the `hash_bytes` of the 41-byte counted
    /// preimage (tag, leaf count, bagged peaks); a receipt is over the
    /// `hash_bytes` of a 193-byte
    /// preimage ([`receipt_message`]). `hash_bytes` absorbs a tag distinct
    /// from `hash_pair`'s and the input length, so the two can only coincide
    /// through a hash collision.
    pub fn receipt(&self, sigil: &Sigil) -> Signature {
        let validator = PublicKey(self.public());
        Signature(SECP256K1.sign_schnorr_no_aux_rand(&receipt_message(&validator, sigil), &self.0))
    }

    /// Sign the block at `ordinal`, holding `bundle` and reaching `root`,
    /// on a network of consensus version `version`.
    /// The caller is the ledger that just sequenced it
    /// ([`Ledger::sequence_block`]); tests sign blocks no ledger made.
    pub(crate) fn sign_block(
        &self,
        version: u32,
        ordinal: u64,
        bundle: &Bundle,
        root: &StateRoot,
    ) -> schnorr::Signature {
        SECP256K1.sign_schnorr_no_aux_rand(&block_message(version, ordinal, bundle, root), &self.0)
    }

    /// Sign `root`, producing a [`SignedRoot`] a client can trust out-of-band.
    /// Not public: outside this crate a root is signed only through
    /// [`Self::attest`], against a ledger that has had it.
    pub(crate) fn sign(&self, root: StateRoot) -> SignedRoot {
        SignedRoot {
            root,
            validator: self.public(),
            signature: SECP256K1.sign_schnorr_no_aux_rand(&signing_message(&root), &self.0),
        }
    }
}

/// A [`StateRoot`] with the validator's BIP340 Schnorr signature over it, so a
/// client can trust a root fetched from an untrusted RPC by checking the
/// signature against the validator's known public key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignedRoot {
    pub root: StateRoot,
    pub validator: XOnlyPublicKey,
    pub signature: schnorr::Signature,
}

impl SignedRoot {
    /// Whether `signature` is a valid attestation of `root` by `validator`.
    /// The caller must *additionally* check `validator` is the validator it
    /// expects — a valid signature by an unknown key proves nothing.
    pub fn verify(&self) -> bool {
        SECP256K1
            .verify_schnorr(
                &self.signature,
                &signing_message(&self.root),
                &self.validator,
            )
            .is_ok()
    }

    /// The attested [`StateRoot`], but only if this root is signed by *exactly*
    /// `expected_validator` and the signature verifies (a valid signature by
    /// any other key proves nothing). `None` otherwise.
    pub fn checked_root(&self, expected_validator: &XOnlyPublicKey) -> Option<StateRoot> {
        (self.validator == *expected_validator && self.verify()).then_some(self.root)
    }

    /// This root as one `expected_validator` attested, or `None` unless
    /// [`Self::checked_root`] passes.
    pub fn attested(&self, expected_validator: &XOnlyPublicKey) -> Option<AttestedRoot> {
        self.checked_root(expected_validator).map(AttestedRoot)
    }
}

/// A validator's answer to a request for a root's signature: the
/// [`SignedRoot`], with the consensus and DA marker its ledger runs. A
/// signature is worth something only to a party on the validator's
/// consensus, so a client compares `consensus` with its own before using it;
/// a node relaying it compares `marker` too, which wallets ignore.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RootAttestation {
    pub signed: SignedRoot,
    pub consensus: Consensus,
    pub marker: String,
}

/// A proof service's response, with the consensus the serving node's ledger
/// runs and the validator's signature over the root it verifies under when
/// the service has it: a vRPC or archive serves hash-only proofs, but may
/// relay the signature so a client is spared the round trip to the
/// validator. A proof from a node on another consensus is over another
/// network's history, so a client compares `consensus` with its own before
/// anything else. The relay is a convenience, not evidence: a client checks
/// the signature against the key it pins exactly as one it fetched itself,
/// and fetches itself when none comes. This lives here, not with the proof
/// types, so removing signatures removes the attested response and leaves
/// the proofs unchanged.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttestedResponse<T> {
    pub response: T,
    pub consensus: Consensus,
    pub attestation: Option<SignedRoot>,
}

/// A [`StateRoot`] with a verified signature by the key its maker checked it
/// against: what a client holds before relying on a proof that verifies
/// under that root. Only [`SignedRoot::attested`] makes one, so code that
/// takes it never handles a signature or a key.
///
/// The type cannot know which key a client pins. That the key checked is the
/// pinned one is the maker's responsibility; the wallet's only maker is
/// `glass_wallet::validator::ValidatorClient`, which is built with that key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AttestedRoot(StateRoot);

impl AttestedRoot {
    pub fn root(&self) -> StateRoot {
        self.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ledger::{LedgerConfig, Pruned};
    use crate::testing::{bundle, sigil, validator_key};

    /// A validator attests any root its ledger has had, the tip or an
    /// earlier one, and no other; the attestation is of that root alone and
    /// by that key alone.
    /// A validator signs roots and receipts with one key: a receipt does not
    /// verify as a signature over the root its sigil is anchored at, nor
    /// that root's signature as a receipt, and only this key's receipt
    /// verifies.
    #[test]
    fn a_receipt_is_not_a_signed_root_nor_the_reverse() {
        use crate::claim::sigil::verify_receipt;
        let key = validator_key(1);
        let validator = PublicKey(key.public());
        let receipt = key.receipt(&sigil(1));
        assert!(verify_receipt(&validator, &sigil(1), &receipt));
        assert!(!verify_receipt(&validator, &sigil(2), &receipt));
        assert!(!verify_receipt(
            &PublicKey(validator_key(2).public()),
            &sigil(1),
            &receipt
        ));
        let root = StateRoot(sigil(1).anchor);
        let signed = key.sign(root);
        assert!(signed.verify());
        let posing = SignedRoot {
            root,
            validator: key.public(),
            signature: receipt.0,
        };
        assert!(!posing.verify());
        assert!(!verify_receipt(
            &validator,
            &sigil(1),
            &Signature(signed.signature)
        ));
    }

    /// The block message is protocol format, so it is pinned. A block
    /// signature verifies for one consensus version, ordinal, bundle and
    /// root under one key, and is not a root signature.
    #[test]
    fn a_block_signature_binds_ordinal_bundle_and_root() {
        use crate::testing::{publisher_key, test_publisher};
        let key = validator_key(5);
        let bundle = test_publisher().sign(vec![sigil(1), sigil(2)]);
        let root = StateRoot([2; 32]);
        let signature = key.sign_block(12, 7, &bundle, &root);
        let verifies = |ordinal, bundle: &Bundle, root: &StateRoot| {
            verify_block(&key.public(), 12, ordinal, bundle, root, &signature)
        };
        assert!(verifies(7, &bundle, &root));
        // Another network's block: the same one under another version.
        for version in [11, 13] {
            assert!(!verify_block(
                &key.public(),
                version,
                7,
                &bundle,
                &root,
                &signature
            ));
        }
        assert!(!verifies(8, &bundle, &root));
        assert!(!verifies(u64::from(u32::MAX) - 1, &bundle, &root));
        assert!(!verifies(7, &bundle, &StateRoot([4; 32])));
        let fewer = test_publisher().sign(vec![sigil(1)]);
        assert!(!verifies(7, &fewer, &root));
        let other_publisher = publisher_key(9).sign(vec![sigil(1), sigil(2)]);
        assert!(!verifies(7, &other_publisher, &root));
        assert!(!verify_block(
            &validator_key(6).public(),
            12,
            7,
            &bundle,
            &root,
            &signature
        ));
        let as_root = SignedRoot {
            root,
            validator: key.public(),
            signature,
        };
        assert!(!as_root.verify());

        let mut preimage = vec![tag::BLOCK_MESSAGE];
        preimage.extend_from_slice(&12u32.to_le_bytes());
        preimage.extend_from_slice(&7u64.to_le_bytes());
        preimage
            .extend_from_slice(bundle_signing_message(&bundle.publisher, &bundle.sigils).as_ref());
        preimage.extend_from_slice(&[2; 32]);
        let message = block_message(12, 7, &bundle, &root);
        assert_eq!(message.as_ref(), &hash_bytes(&preimage));
        assert_eq!(
            hex::encode(message.as_ref()),
            "995d3a52c8e1c2b366e8d99af37f1a26506cb5544f1b84a0b54caf7ba88df598"
        );
    }

    #[test]
    fn attests_only_roots_the_ledger_has_had() {
        let key = validator_key(5);
        let mut ledger = Ledger::<Pruned>::new_for_testing(LedgerConfig::new(4));
        ledger.ingest_block(1, [bundle(&[sigil(1)])]);
        let earlier = ledger.root();
        ledger.ingest_block(2, [bundle(&[sigil(2)])]);
        let tip = ledger.root();

        for root in [StateRoot::genesis(), earlier, tip] {
            let signed = key.attest(&ledger, &root).expect("a root in the history");
            assert_eq!(signed.attested(&key.public()).map(|a| a.root()), Some(root));
        }
        assert!(key.attest(&ledger, &StateRoot([0xab; 32])).is_none());

        let signed = key.attest(&ledger, &earlier).unwrap();
        assert!(signed.attested(&validator_key(6).public()).is_none());
        let forged = SignedRoot {
            root: tip,
            ..signed
        };
        assert!(forged.attested(&key.public()).is_none());
    }
}
